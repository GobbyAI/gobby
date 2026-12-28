//! External MCP client: the connection [`Pool`] and its wire types.
//!
//! The pool runs the MCP protocol for fully resolved [`ServerSpec`]s. It keys each connection
//! by server id, and owns connect retry, the circuit, idle close and the `call_id` registry.
//! Nothing activates it yet. `docs/contracts/mcp-multiplexer.md` states its contract.

mod http;
pub mod launch_env;
#[cfg(unix)]
mod launch_files;
mod sse;
mod stdio;
pub mod wire;

use std::collections::{HashMap, VecDeque};
use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use futures_util::future::join_all;
use rmcp::model::{
    CallToolRequest, CallToolRequestParams, ClientRequest, ListToolsRequest, ReadResourceRequest,
    ReadResourceRequestParams, ServerResult,
};
use rmcp::service::{PeerRequestOptions, RequestHandle, RunningService};
use rmcp::{Peer, RoleClient, ServiceError};
use sha2::{Digest, Sha256};
use tokio::sync::Notify;
use tokio::time::{Instant, sleep, sleep_until};

pub use wire::{McpError, McpErrorCode, McpOp, McpReply, McpRequest, ServerSpec, Transport};

/// The pool's timing and bounds. [`PoolConfig::default`] is the production policy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PoolConfig {
    /// The wait before each connect retry; its length is the retry count.
    pub connect_retry_delays: Vec<Duration>,
    /// Consecutive failed connects that open the circuit.
    pub circuit_threshold: u32,
    /// How long an open circuit refuses before one half-open probe.
    pub circuit_window: Duration,
    /// How long a connection with no request stays open.
    pub idle_timeout: Duration,
    /// How long a cancel for an unknown `call_id` is remembered.
    pub tombstone_ttl: Duration,
    /// The most tombstones kept; the oldest is evicted first.
    pub tombstone_cap: usize,
    /// The executable hosting the private child watchdog (`<host> --child-watchdog <endpoint>`).
    /// Every stdio server runs under it, so the server's tree is reaped when this process dies.
    pub watchdog_host: PathBuf,
    /// The owner-only file every stdio server's stderr is appended to on Unix. The launch checks
    /// the file and its directory, which it makes private. The caller must have admitted every
    /// directory above that one as trusted: the default's is the Gobby home.
    pub server_log: PathBuf,
}

impl Default for PoolConfig {
    fn default() -> Self {
        Self {
            connect_retry_delays: vec![
                Duration::from_secs(1),
                Duration::from_secs(2),
                Duration::from_secs(4),
            ],
            circuit_threshold: 3,
            circuit_window: Duration::from_secs(30),
            idle_timeout: Duration::from_secs(300),
            tombstone_ttl: Duration::from_secs(600),
            tombstone_cap: 4096,
            watchdog_host: running_executable(),
            server_log: gobby_core::gobby_home()
                .map(|home| home.join("logs").join("mcp-servers.log"))
                .unwrap_or_default(),
        }
    }
}

/// This process's executable. On Linux it is `/proc/self/exe`, which still runs the live binary
/// after a new-inode promote leaves `current_exe()` naming a deleted path. An unresolved path
/// stays empty, so every stdio connect fails rather than running a server unsupervised.
fn running_executable() -> PathBuf {
    if cfg!(target_os = "linux") {
        PathBuf::from("/proc/self/exe")
    } else {
        std::env::current_exe().unwrap_or_default()
    }
}

/// One server the pool has tried, as status reports it. It carries no spec value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectionStatus {
    pub server_id: String,
    pub transport: Transport,
    pub connected: bool,
    pub in_flight: usize,
    /// Consecutive failed connects, counted before any retry wait; a connect resets it.
    pub failed_connects: u32,
}

/// The external-MCP connection pool.
pub struct Pool {
    config: PoolConfig,
    state: Arc<Mutex<State>>,
}

#[derive(Default)]
struct State {
    servers: HashMap<String, Server>,
    calls: HashMap<String, Arc<CancelSignal>>,
    tombstones: Tombstones,
    shut_down: bool,
}

/// One server's connection, circuit and load.
struct Server {
    transport: Transport,
    /// Serializes connects to this server.
    gate: Arc<tokio::sync::Mutex<()>>,
    connection: Option<Arc<Connection>>,
    failed_connects: u32,
    /// When the circuit last opened; `None` while it is closed.
    opened_at: Option<Instant>,
    in_flight: usize,
    last_used: Instant,
}

impl Server {
    fn new(transport: Transport) -> Self {
        Self {
            transport,
            gate: Arc::default(),
            connection: None,
            failed_connects: 0,
            opened_at: None,
            in_flight: 0,
            last_used: Instant::now(),
        }
    }
}

enum Circuit {
    Closed,
    Open { recovery: Duration },
    HalfOpen,
}

/// A connected server: its MCP session and, for stdio, the process tree that serves it.
struct Launched {
    service: RunningService<RoleClient, ()>,
    child: Option<gobby_core::child::OwnedChild>,
}

/// Why a connect failed. It carries no detail, because the cause can name a spec value.
enum ConnectError {
    Failed,
    /// The server refused the credentials, with its challenge when present.
    Unauthorized(Option<String>),
}

enum CheckedError<E> {
    Transport(Box<McpError>),
    Policy(E),
}

impl<E> From<Box<McpError>> for CheckedError<E> {
    fn from(error: Box<McpError>) -> Self {
        Self::Transport(error)
    }
}

async fn launch(spec: &ServerSpec, config: &PoolConfig) -> Result<Launched, ConnectError> {
    match spec.transport {
        Transport::Stdio => stdio::launch(spec, config)
            .await
            .map_err(|()| ConnectError::Failed),
        Transport::Http | Transport::Sse => http::launch(spec).await,
    }
}

/// How long an HTTP session gets to end. rmcp allows its DELETE five seconds.
const SESSION_CLOSE: Duration = Duration::from_secs(6);

/// A live MCP session with one server.
struct Connection {
    fingerprint: [u8; 32],
    peer: Peer<RoleClient>,
    service: Mutex<Option<RunningService<RoleClient, ()>>>,
    child: tokio::sync::Mutex<Option<gobby_core::child::OwnedChild>>,
    /// Set when a message could not be delivered: the connection takes no further request.
    failed: AtomicBool,
}

impl Connection {
    fn is_closed(&self) -> bool {
        self.failed.load(Ordering::Acquire) || self.peer.is_transport_closed()
    }

    /// Ends the session, then stops the server's process tree if it has one.
    async fn close(&self) {
        let service = self
            .service
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let child = self.child.lock().await.take();
        if let Some(mut child) = child {
            drop(service);
            let _ = child.stop(stdio::stop_ladder()).await;
        } else if let Some(mut service) = service {
            let _ = service.close_with_timeout(SESSION_CLOSE).await;
        }
    }
}

/// The cancel flag of one registered call.
#[derive(Default)]
struct CancelSignal {
    fired: AtomicBool,
    notify: Notify,
}

impl CancelSignal {
    /// Fires the signal; true for the first fire only.
    fn fire(&self) -> bool {
        let first = !self.fired.swap(true, Ordering::SeqCst);
        self.notify.notify_waiters();
        first
    }

    fn is_fired(&self) -> bool {
        self.fired.load(Ordering::SeqCst)
    }

    async fn fired(&self) {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_fired() {
                return;
            }
            notified.await;
        }
    }
}

/// Cancels that arrived before their call, oldest first.
#[derive(Default)]
struct Tombstones(VecDeque<(String, Instant)>);

impl Tombstones {
    fn prune(&mut self, now: Instant, ttl: Duration) {
        while self
            .0
            .front()
            .is_some_and(|(_, at)| now.saturating_duration_since(*at) >= ttl)
        {
            self.0.pop_front();
        }
    }

    fn contains(&self, call_id: &str) -> bool {
        self.0.iter().any(|(id, _)| id == call_id)
    }

    fn remember(&mut self, call_id: &str, now: Instant, ttl: Duration, cap: usize) {
        self.prune(now, ttl);
        if self.contains(call_id) {
            return;
        }
        self.0.push_back((call_id.to_owned(), now));
        while self.0.len() > cap {
            self.0.pop_front();
        }
    }
}

/// Removes a call's registry entry when its request ends.
struct Registered<'a> {
    state: &'a Mutex<State>,
    call_id: &'a str,
}

impl Drop for Registered<'_> {
    fn drop(&mut self) {
        lock(self.state).calls.remove(self.call_id);
    }
}

/// Counts one request on a server while it is upstream.
struct InFlight<'a> {
    state: &'a Mutex<State>,
    server_id: &'a str,
}

impl<'a> InFlight<'a> {
    fn enter(state: &'a Mutex<State>, server_id: &'a str) -> Self {
        if let Some(server) = lock(state).servers.get_mut(server_id) {
            server.in_flight += 1;
            server.last_used = Instant::now();
        }
        Self { state, server_id }
    }
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        if let Some(server) = lock(self.state).servers.get_mut(self.server_id) {
            server.in_flight = server.in_flight.saturating_sub(1);
            server.last_used = Instant::now();
        }
    }
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

fn error(code: McpErrorCode, message: &str) -> Box<McpError> {
    Box::new(McpError::new(code, message))
}

fn cancelled() -> Box<McpError> {
    error(McpErrorCode::Cancelled, "the call was cancelled")
}

fn shut_down() -> Box<McpError> {
    error(McpErrorCode::InvalidRequest, "the pool is shut down")
}

fn timed_out() -> Box<McpError> {
    error(McpErrorCode::Timeout, "the call's deadline passed")
}

fn whole_millis(duration: Duration) -> u64 {
    let millis = duration.as_nanos().div_ceil(1_000_000);
    u64::try_from(millis).unwrap_or(u64::MAX).max(1)
}

/// The SHA-256 of the spec's canonical JSON: fixed field order, sorted maps.
fn fingerprint(spec: &ServerSpec) -> [u8; 32] {
    let canonical = serde_json::to_vec(spec).unwrap_or_default();
    Sha256::digest(canonical).into()
}

/// The upstream request for `request`, or why it is malformed.
fn upstream(request: &McpRequest) -> Result<ClientRequest, Box<McpError>> {
    let invalid = |message| error(McpErrorCode::InvalidRequest, message);
    match request.op {
        McpOp::ListTools => Ok(ClientRequest::ListToolsRequest(ListToolsRequest::default())),
        McpOp::CallTool => {
            let tool = request
                .tool
                .as_deref()
                .ok_or_else(|| invalid("call_tool needs a tool"))?;
            let params: CallToolRequestParams = serde_json::from_value(
                serde_json::json!({"name": tool, "arguments": request.arguments}),
            )
            .map_err(|_| invalid("call_tool arguments are not an object"))?;
            Ok(ClientRequest::CallToolRequest(CallToolRequest::new(params)))
        }
        McpOp::ReadResource => {
            let uri = request
                .uri
                .as_deref()
                .ok_or_else(|| invalid("read_resource needs a uri"))?;
            let params: ReadResourceRequestParams =
                serde_json::from_value(serde_json::json!({ "uri": uri }))
                    .map_err(|_| invalid("read_resource needs a string uri"))?;
            Ok(ClientRequest::ReadResourceRequest(
                ReadResourceRequest::new(params),
            ))
        }
    }
}

impl Pool {
    pub fn new(config: PoolConfig) -> Self {
        Self {
            config,
            state: Arc::default(),
        }
    }

    /// Runs one request under its `call_id` and budget.
    pub async fn request(&self, request: McpRequest) -> McpReply {
        match self
            .request_checked(&request, || async { Ok::<(), Infallible>(()) })
            .await
        {
            Ok(reply) => reply,
            Err(never) => match never {},
        }
    }

    /// Revalidates live registry authority before a connection and before submission.
    pub(crate) async fn request_checked<E, F>(
        &self,
        request: &McpRequest,
        current: impl Fn() -> F + Sync,
    ) -> Result<McpReply, E>
    where
        F: Future<Output = Result<(), E>> + Send,
    {
        let deadline = Instant::now() + Duration::from_millis(request.timeout_ms);
        let signal = match self.register(&request.call_id) {
            Ok(signal) => signal,
            Err(failure) => return Ok(McpReply::Err(*failure)),
        };
        let _registered = Registered {
            state: &self.state,
            call_id: &request.call_id,
        };
        match self.run(request, deadline, &signal, current).await {
            Ok(reply) => Ok(reply),
            Err(CheckedError::Transport(error)) => Ok(McpReply::Err(*error)),
            Err(CheckedError::Policy(error)) => Err(error),
        }
    }

    /// Cancels `call_id`. True when it reached a registered call; otherwise it leaves a
    /// tombstone, or does nothing for a duplicate.
    pub fn cancel(&self, call_id: &str) -> bool {
        let mut state = lock(&self.state);
        if let Some(signal) = state.calls.get(call_id) {
            return signal.fire();
        }
        let (ttl, cap) = (self.config.tombstone_ttl, self.config.tombstone_cap);
        state.tombstones.remember(call_id, Instant::now(), ttl, cap);
        false
    }

    /// Closes the connection for one server, or every connection for `None`. A connect in
    /// progress to that server finishes first, so its connection is closed too.
    pub async fn disconnect(&self, server_id: Option<&str>) {
        self.disconnect_unless(server_id, None, false).await;
    }

    /// Retires a registry server's old connection without closing a replacement that won the gate.
    pub(crate) async fn disconnect_stale(&self, server_id: &str, current: Option<&ServerSpec>) {
        self.disconnect_unless(Some(server_id), current.map(fingerprint), true)
            .await;
    }

    async fn disconnect_unless(
        &self,
        server_id: Option<&str>,
        keep: Option<[u8; 32]>,
        reset_circuit: bool,
    ) {
        let gates: Vec<_> = lock(&self.state)
            .servers
            .iter()
            .filter(|(id, _)| server_id.is_none_or(|wanted| wanted == id.as_str()))
            .map(|(id, server)| (id.clone(), Arc::clone(&server.gate)))
            .collect();
        join_all(gates.into_iter().map(|(id, gate)| async move {
            let _turn = gate.lock().await;
            let connection = lock(&self.state).servers.get_mut(&id).and_then(|server| {
                if server
                    .connection
                    .as_ref()
                    .is_some_and(|connection| Some(connection.fingerprint) == keep)
                {
                    return None;
                }
                if reset_circuit {
                    server.failed_connects = 0;
                    server.opened_at = None;
                }
                server.connection.take()
            });
            if let Some(connection) = connection {
                connection.close().await;
            }
        }))
        .await;
    }

    /// Every server the pool has tried, ordered by id.
    pub fn status(&self) -> Vec<ConnectionStatus> {
        let state = lock(&self.state);
        let mut status: Vec<_> = state
            .servers
            .iter()
            .map(|(id, server)| ConnectionStatus {
                server_id: id.clone(),
                transport: server.transport,
                connected: server
                    .connection
                    .as_ref()
                    .is_some_and(|connection| !connection.is_closed()),
                in_flight: server.in_flight,
                failed_connects: server.failed_connects,
            })
            .collect();
        status.sort_by(|left, right| left.server_id.cmp(&right.server_id));
        status
    }

    /// Refuses new requests and connects, then closes every connection and stops every server
    /// process. It returns once every connect in progress has finished and been closed.
    pub async fn shutdown(&self) {
        {
            let mut state = lock(&self.state);
            state.shut_down = true;
            for call in state.calls.values() {
                call.fire();
            }
        }
        self.disconnect(None).await;
    }

    fn register(&self, call_id: &str) -> Result<Arc<CancelSignal>, Box<McpError>> {
        let mut state = lock(&self.state);
        if state.shut_down {
            return Err(shut_down());
        }
        state
            .tombstones
            .prune(Instant::now(), self.config.tombstone_ttl);
        if state.tombstones.contains(call_id) {
            return Err(cancelled());
        }
        if state.calls.contains_key(call_id) {
            return Err(error(
                McpErrorCode::InvalidRequest,
                "the call_id is already in flight",
            ));
        }
        let signal = Arc::new(CancelSignal::default());
        state.calls.insert(call_id.to_owned(), Arc::clone(&signal));
        Ok(signal)
    }

    async fn run<E, F>(
        &self,
        request: &McpRequest,
        deadline: Instant,
        signal: &CancelSignal,
        current: impl Fn() -> F + Sync,
    ) -> Result<McpReply, CheckedError<E>>
    where
        F: Future<Output = Result<(), E>> + Send,
    {
        let upstream = upstream(request)?;
        let spec = &request.server;
        if request.timeout_ms == 0 {
            return Err(timed_out().into());
        }
        let fingerprint = fingerprint(spec);
        let mut retired: Option<Arc<Connection>> = None;
        loop {
            let connection = self
                .connection(
                    spec,
                    fingerprint,
                    retired.as_ref(),
                    deadline,
                    signal,
                    &current,
                )
                .await?;
            // The last checks before the upstream write.
            if let Err(refusal) = unless_ended(current(), signal, deadline).await? {
                self.retire(&spec.id, connection);
                return Err(CheckedError::Policy(refusal));
            }
            if signal.is_fired() {
                return Err(cancelled().into());
            }
            if Instant::now() >= deadline {
                return Err(timed_out().into());
            }
            let _in_flight = InFlight::enter(&self.state, &spec.id);
            let options = PeerRequestOptions::no_options();
            // Submission queues the request for the connection's writer. A submission dropped
            // before it completes queued nothing, so ending it here writes nothing upstream.
            let submission = connection
                .peer
                .send_cancellable_request(upstream.clone(), options);
            match unless_ended(submission, signal, deadline).await? {
                Ok(handle) => {
                    let reply = reply(handle, &connection, deadline, signal).await;
                    if connection.failed.load(Ordering::Acquire) {
                        self.retire(&spec.id, connection);
                    }
                    return Ok(reply);
                }
                // Nothing was written: a connection found closed reconnects once.
                Err(_) if retired.is_none() => retired = Some(connection),
                Err(_) => {
                    return Err(error(
                        McpErrorCode::TransportClosed,
                        "the server closed before the request was sent",
                    )
                    .into());
                }
            }
        }
    }

    /// The pooled connection for `spec`, connecting under the retry and circuit policy. A
    /// pooled connection that is `retired`, closed or of another fingerprint is closed and
    /// replaced. Every connect and close runs under the server's gate, which `disconnect` takes.
    async fn connection<E, F>(
        &self,
        spec: &ServerSpec,
        fingerprint: [u8; 32],
        retired: Option<&Arc<Connection>>,
        deadline: Instant,
        signal: &CancelSignal,
        current: &(impl Fn() -> F + Sync),
    ) -> Result<Arc<Connection>, CheckedError<E>>
    where
        F: Future<Output = Result<(), E>> + Send,
    {
        let gate = {
            let mut state = lock(&self.state);
            let server = state
                .servers
                .entry(spec.id.clone())
                .or_insert_with(|| Server::new(spec.transport));
            Arc::clone(&server.gate)
        };
        let (_turn, now, circuit) = loop {
            let turn = tokio::select! {
                turn = Arc::clone(&gate).lock_owned() => turn,
                () = signal.fired() => return Err(cancelled().into()),
                () = sleep_until(deadline) => return Err(timed_out().into()),
            };
            unless_ended(current(), signal, deadline)
                .await?
                .map_err(CheckedError::Policy)?;
            let now = Instant::now();
            let (stale, circuit) = {
                let mut state = lock(&self.state);
                if state.shut_down {
                    return Err(shut_down().into());
                }
                let Some(server) = state.servers.get_mut(&spec.id) else {
                    return Err(error(McpErrorCode::ConnectFailed, "the server was removed").into());
                };
                server.transport = spec.transport;
                if let Some(pooled) = &server.connection
                    && pooled.fingerprint == fingerprint
                    && !pooled.is_closed()
                    && !retired.is_some_and(|retired| Arc::ptr_eq(pooled, retired))
                {
                    return Ok(Arc::clone(pooled));
                }
                let circuit = match server.opened_at {
                    None => Circuit::Closed,
                    Some(opened) => {
                        let open_for = now.saturating_duration_since(opened);
                        match self.config.circuit_window.checked_sub(open_for) {
                            Some(recovery) if !recovery.is_zero() => Circuit::Open { recovery },
                            _ => Circuit::HalfOpen,
                        }
                    }
                };
                (server.connection.take(), circuit)
            };
            let Some(stale) = stale else {
                break (turn, now, circuit);
            };
            // The close keeps the gate, so `disconnect` and `shutdown` wait for it while this
            // request waits for the gate again under its own cancel and deadline.
            tokio::spawn(async move {
                let _turn = turn;
                stale.close().await;
            });
        };
        let attempts = match circuit {
            Circuit::Closed => self.config.connect_retry_delays.len() + 1,
            Circuit::HalfOpen => 1,
            Circuit::Open { recovery } => {
                let mut refusal = error(McpErrorCode::CircuitOpen, "the server's circuit is open");
                refusal.recovery_in_ms = Some(whole_millis(recovery));
                return Err(refusal.into());
            }
        };
        let connect_deadline = deadline.min(now + Duration::from_millis(spec.connect_timeout_ms));
        let expired = || {
            if connect_deadline < deadline {
                error(McpErrorCode::ConnectFailed, "the connect timed out")
            } else {
                timed_out()
            }
        };
        for attempt in 0..attempts {
            if attempt > 0 {
                unless_ended(current(), signal, connect_deadline)
                    .await?
                    .map_err(CheckedError::Policy)?;
            }
            if signal.is_fired() {
                return Err(cancelled().into());
            }
            // No server starts once the budget is spent; the select below may poll either branch
            // first.
            if Instant::now() >= connect_deadline {
                return Err(expired().into());
            }
            let launched = tokio::select! {
                launched = launch(spec, &self.config) => Some(launched),
                () = signal.fired() => return Err(cancelled().into()),
                () = sleep_until(connect_deadline) => None,
            };
            match launched {
                Some(Ok(launched)) => return Ok(self.connected(spec, fingerprint, launched)),
                // The same credentials would be refused again, and new ones must not find the
                // circuit open, so a refusal is neither retried nor counted.
                Some(Err(ConnectError::Unauthorized(challenge))) => {
                    return Err(unauthorized(challenge).into());
                }
                Some(Err(ConnectError::Failed)) => self.record_failure(&spec.id),
                None => {
                    self.record_failure(&spec.id);
                    return Err(expired().into());
                }
            }
            if let Some(delay) = self.config.connect_retry_delays.get(attempt)
                && attempt + 1 < attempts
            {
                tokio::select! {
                    () = sleep(*delay) => {}
                    () = signal.fired() => return Err(cancelled().into()),
                    () = sleep_until(connect_deadline) => return Err(expired().into()),
                }
            }
        }
        Err(error(
            McpErrorCode::ConnectFailed,
            "the server could not be connected",
        )
        .into())
    }

    /// Counts a failed connect; at the threshold, and on a failed probe, the circuit opens.
    fn record_failure(&self, server_id: &str) {
        if let Some(server) = lock(&self.state).servers.get_mut(server_id) {
            server.failed_connects = server.failed_connects.saturating_add(1);
            if server.failed_connects >= self.config.circuit_threshold {
                server.opened_at = Some(Instant::now());
            }
        }
    }

    /// Closes a failed connection under the server's gate, from a task so its reply never waits.
    fn retire(&self, server_id: &str, connection: Arc<Connection>) {
        let state = Arc::clone(&self.state);
        let server_id = server_id.to_owned();
        tokio::spawn(async move {
            let gate = lock(&state)
                .servers
                .get(&server_id)
                .map(|server| Arc::clone(&server.gate));
            let Some(gate) = gate else { return };
            let _turn = gate.lock().await;
            if let Some(server) = lock(&state).servers.get_mut(&server_id)
                && pooled(server, &Arc::downgrade(&connection))
            {
                server.connection = None;
            }
            connection.close().await;
        });
    }

    /// Pools a fresh connection, closes the circuit and starts its idle watch.
    fn connected(
        &self,
        spec: &ServerSpec,
        fingerprint: [u8; 32],
        launched: Launched,
    ) -> Arc<Connection> {
        let connection = Arc::new(Connection {
            fingerprint,
            peer: launched.service.peer().clone(),
            service: Mutex::new(Some(launched.service)),
            child: tokio::sync::Mutex::new(launched.child),
            failed: AtomicBool::new(false),
        });
        if let Some(server) = lock(&self.state).servers.get_mut(&spec.id) {
            server.connection = Some(Arc::clone(&connection));
            server.failed_connects = 0;
            server.opened_at = None;
            server.last_used = Instant::now();
        }
        tokio::spawn(watch_idle(
            Arc::downgrade(&self.state),
            spec.id.clone(),
            Arc::downgrade(&connection),
            self.config.idle_timeout,
        ));
        connection
    }
}

/// Runs `step` unless the call is cancelled or its deadline passes first. Both take priority
/// over a `step` that becomes ready at the same poll, so an ended call never completes it.
async fn unless_ended<T>(
    step: impl Future<Output = T>,
    signal: &CancelSignal,
    deadline: Instant,
) -> Result<T, Box<McpError>> {
    tokio::select! {
        biased;
        () = signal.fired() => Err(cancelled()),
        () = sleep_until(deadline) => Err(timed_out()),
        done = step => Ok(done),
    }
}

/// Waits for the upstream answer, a cancel or the deadline. A cancel or the deadline sends
/// `notifications/cancelled` upstream from a spawned task, so the reply never waits on it.
async fn reply(
    mut handle: RequestHandle<RoleClient>,
    connection: &Connection,
    deadline: Instant,
    signal: &CancelSignal,
) -> McpReply {
    let (ended, reason) = tokio::select! {
        response = &mut handle.rx => return answer(response, connection),
        () = signal.fired() => (cancelled(), "cancelled"),
        () = sleep_until(deadline) => (timed_out(), "deadline"),
    };
    tokio::spawn(async move {
        let _ = handle.cancel(Some(reason.to_owned())).await;
    });
    McpReply::Err(*ended)
}

fn answer(
    response: Result<Result<ServerResult, ServiceError>, tokio::sync::oneshot::error::RecvError>,
    connection: &Connection,
) -> McpReply {
    match response {
        Ok(Ok(result)) => match serde_json::to_value(result) {
            Ok(result) => McpReply::Ok {
                result,
                connected: !connection.is_closed(),
            },
            Err(_) => McpReply::Err(*error(
                McpErrorCode::ServerError,
                "the server's result could not be read",
            )),
        },
        Ok(Err(ServiceError::McpError(upstream))) => {
            let mut failure = McpError::new(McpErrorCode::ServerError, upstream.message);
            failure.rpc_code = Some(upstream.code.0);
            failure.data = upstream.data;
            McpReply::Err(failure)
        }
        Ok(Err(failure)) => {
            let refusal = match &failure {
                ServiceError::TransportSend(failure) => {
                    connection.failed.store(true, Ordering::Release);
                    http::refusal(failure)
                }
                _ => None,
            };
            McpReply::Err(*refusal.map_or_else(closed_after_sending, unauthorized))
        }
        Err(_) => McpReply::Err(*closed_after_sending()),
    }
}

fn closed_after_sending() -> Box<McpError> {
    error(
        McpErrorCode::TransportClosed,
        "the server closed after the request was sent",
    )
}

fn unauthorized(challenge: Option<String>) -> Box<McpError> {
    let mut refusal = error(
        McpErrorCode::Unauthorized,
        "the server refused the credentials",
    );
    refusal.www_authenticate = challenge;
    refusal
}

/// Closes `connection` once it has been idle for `idle`, unless it was replaced first.
async fn watch_idle(
    state: Weak<Mutex<State>>,
    server_id: String,
    connection: Weak<Connection>,
    idle: Duration,
) {
    loop {
        let wake = {
            let Some(state) = state.upgrade() else { return };
            let guard = lock(&state);
            let Some(server) = guard.servers.get(&server_id) else {
                return;
            };
            if !pooled(server, &connection) {
                return;
            }
            if server.in_flight > 0 {
                Instant::now() + idle
            } else {
                server.last_used + idle
            }
        };
        sleep_until(wake).await;
        let Some(gate) = state.upgrade().and_then(|state| {
            let guard = lock(&state);
            guard
                .servers
                .get(&server_id)
                .map(|server| Arc::clone(&server.gate))
        }) else {
            return;
        };
        let _turn = gate.lock().await;
        let idle_out = {
            let Some(state) = state.upgrade() else { return };
            let mut guard = lock(&state);
            let Some(server) = guard.servers.get_mut(&server_id) else {
                return;
            };
            if !pooled(server, &connection) {
                return;
            }
            let quiet = server.in_flight == 0 && server.last_used + idle <= Instant::now();
            quiet.then(|| server.connection.take()).flatten()
        };
        if let Some(idle_out) = idle_out {
            idle_out.close().await;
            return;
        }
    }
}

fn pooled(server: &Server, connection: &Weak<Connection>) -> bool {
    server
        .connection
        .as_ref()
        .is_some_and(|pooled| std::ptr::eq(Arc::as_ptr(pooled), connection.as_ptr()))
}

#[cfg(test)]
mod tests {
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};

    use super::*;

    /// Polls `ended` once: pending while nothing is ready, then `step` and the ending are made
    /// ready together before the second poll.
    async fn race(signal: &CancelSignal, elapse: Duration, end: impl FnOnce()) -> McpErrorCode {
        let deadline = Instant::now() + Duration::from_millis(10);
        let (ready, step) = tokio::sync::oneshot::channel::<()>();
        let mut ended = pin!(unless_ended(step, signal, deadline));
        let mut context = Context::from_waker(Waker::noop());
        assert!(ended.as_mut().poll(&mut context).is_pending());
        ready.send(()).expect("the step is still awaited");
        end();
        tokio::time::advance(elapse).await;
        match ended.as_mut().poll(&mut context) {
            Poll::Ready(Err(failure)) => failure.code,
            Poll::Ready(Ok(_)) => panic!("an ended call completed its step"),
            Poll::Pending => panic!("an ended call is still pending"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_deadline_ready_with_the_step_wins() {
        let signal = CancelSignal::default();
        let code = race(&signal, Duration::from_millis(10), || {}).await;
        assert_eq!(code, McpErrorCode::Timeout);
    }

    #[tokio::test(start_paused = true)]
    async fn a_cancel_ready_with_the_step_wins() {
        let signal = CancelSignal::default();
        let code = race(&signal, Duration::ZERO, || {
            signal.fire();
        })
        .await;
        assert_eq!(code, McpErrorCode::Cancelled);
    }
}

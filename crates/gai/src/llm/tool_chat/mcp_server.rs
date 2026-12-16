//! One-run loopback tool transport.

use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, FromRequest, Request, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::{Router, routing::post};
use gobby_core::ai::generation::{
    StopReason, ToolCall, ToolError, ToolExecutor, ToolLoopLimits, ToolSchema,
};
use gobby_core::constant_time_eq;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::{Notify, watch};
use tokio::task::JoinHandle;
use uuid::Uuid;

const PROTOCOL_VERSION: &str = "2025-06-18";
const MAX_REQUEST_BYTES: usize = 1024 * 1024;

/// One provider run's loopback server handle.
pub struct ToolRuntimeMcpServer {
    address: SocketAddr,
    run: Arc<Run>,
    // Closing the sender shuts down both the accept loop and pending body reads.
    shutdown: watch::Sender<()>,
    task: JoinHandle<io::Result<()>>,
}

impl ToolRuntimeMcpServer {
    /// Starts the loopback listener for the supplied run's executor.
    pub async fn start(
        executor: Arc<dyn ToolExecutor>,
        limits: ToolLoopLimits,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let address = listener.local_addr()?;
        let (shutdown, mut shutdown_signal) = watch::channel(());
        let run = Arc::new(Run {
            authorization: format!(
                "Bearer {}{}",
                Uuid::new_v4().simple(),
                Uuid::new_v4().simple()
            ),
            schemas: executor.schemas(),
            executor,
            limits,
            budget: Mutex::new(Budget::default()),
            active_calls: AtomicUsize::new(0),
            calls_drained: Notify::new(),
            budget_refused: Notify::new(),
            shutdown: shutdown_signal.clone(),
        });
        let router = Router::new()
            .route("/mcp", post(handle))
            .layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES))
            .with_state(Arc::clone(&run));
        let task = tokio::spawn(async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(async move {
                    let _ = shutdown_signal.changed().await;
                })
                .await
        });
        Ok(Self {
            address,
            run,
            shutdown,
            task,
        })
    }

    /// Address of the run-local listener.
    pub fn address(&self) -> SocketAddr {
        self.address
    }

    /// Authorization header for this run's provider client.
    pub fn authorization_header(&self) -> &str {
        &self.run.authorization
    }

    pub(super) fn tool_names(&self) -> impl Iterator<Item = &str> {
        self.run.schemas.iter().map(|schema| schema.name.as_str())
    }

    /// Accounts for one provider turn.
    pub fn record_turn(&self) {
        let mut budget = self.run.budget();
        budget.turns = budget.turns.saturating_add(1);
    }

    /// Reports the first refused reservation to the single owning exchange.
    pub(super) async fn wait_for_budget_refusal(&self) -> StopReason {
        loop {
            if let Some(reason) = self.run.budget().refused {
                return reason;
            }
            self.run.budget_refused.notified().await;
        }
    }

    /// Stops the listener and awaits its teardown.
    pub async fn stop(self) -> io::Result<()> {
        self.stop_and_count().await.map(|_| ())
    }

    pub(super) async fn stop_and_count(self) -> io::Result<usize> {
        let Self {
            run,
            shutdown,
            task,
            ..
        } = self;
        drop(shutdown);
        let result = task.await.map_err(io::Error::other);
        while run.active_calls.load(Ordering::Acquire) != 0 {
            run.calls_drained.notified().await;
        }
        result??;
        let calls = run.budget().calls;
        Ok(calls)
    }
}

struct Run {
    authorization: String,
    schemas: Vec<ToolSchema>,
    executor: Arc<dyn ToolExecutor>,
    limits: ToolLoopLimits,
    budget: Mutex<Budget>,
    active_calls: AtomicUsize,
    calls_drained: Notify,
    budget_refused: Notify,
    shutdown: watch::Receiver<()>,
}

#[derive(Default)]
struct Budget {
    turns: usize,
    calls: usize,
    refused: Option<StopReason>,
}

impl Run {
    fn budget(&self) -> MutexGuard<'_, Budget> {
        self.budget.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn reserve_call(&self) -> Result<(), StopReason> {
        let mut budget = self.budget();
        let reason = if self
            .limits
            .max_turns
            .is_some_and(|limit| budget.turns >= limit)
        {
            StopReason::MaxTurns
        } else if budget.calls >= self.limits.max_tool_calls {
            StopReason::MaxToolCalls
        } else {
            budget.calls += 1;
            return Ok(());
        };
        if budget.refused.is_none() {
            budget.refused = Some(reason);
            self.budget_refused.notify_one();
        }
        Err(reason)
    }
}

async fn handle(State(run): State<Arc<Run>>, request: Request) -> Response {
    let mut authorization = request.headers().get_all(header::AUTHORIZATION).iter();
    let recognized = authorization
        .next()
        .is_some_and(|value| constant_time_eq(value.as_bytes(), run.authorization.as_bytes()));
    if !recognized || authorization.next().is_some() {
        return StatusCode::UNAUTHORIZED.into_response();
    }

    let mut shutdown = run.shutdown.clone();
    let bytes = tokio::select! {
        biased;
        _ = shutdown.changed() => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        body = Bytes::from_request(request, &()) => body,
    };
    let payload = match bytes {
        Ok(bytes) => serde_json::from_slice::<Value>(&bytes),
        Err(error) if error.status() == StatusCode::PAYLOAD_TOO_LARGE => {
            return StatusCode::PAYLOAD_TOO_LARGE.into_response();
        }
        Err(_) => return rpc_error(&Value::Null, -32700, "Parse error"),
    };
    let payload = match payload {
        Ok(payload) => payload,
        Err(_) => return rpc_error(&Value::Null, -32700, "Parse error"),
    };
    let id = &payload["id"];
    let Some(method) = payload["method"].as_str() else {
        return rpc_error(id, -32600, "Invalid Request");
    };
    if method == "notifications/initialized" || payload.get("id").is_none() {
        return StatusCode::ACCEPTED.into_response();
    }

    let params = &payload["params"];
    match method {
        "initialize" => rpc_result(
            id,
            json!({
                "protocolVersion": params["protocolVersion"].as_str().unwrap_or(PROTOCOL_VERSION),
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "gobby-tool-loop", "version": "1.0.0"}
            }),
        ),
        "ping" => rpc_result(id, json!({})),
        "tools/list" => {
            let tools: Vec<_> = run
                .schemas
                .iter()
                .map(|schema| {
                    json!({
                        "name": schema.name,
                        "description": schema.description,
                        "inputSchema": schema.parameters
                    })
                })
                .collect();
            rpc_result(id, json!({"tools": tools}))
        }
        "tools/call" => call_tool(&run, id, params).await,
        _ => rpc_error(id, -32601, &format!("Method not found: {method}")),
    }
}

async fn call_tool(run: &Arc<Run>, id: &Value, params: &Value) -> Response {
    let Some(name) = params["name"].as_str() else {
        return rpc_error(id, -32602, "Invalid tools/call params");
    };
    if let Err(reason) = run.reserve_call() {
        return tool_result(
            id,
            format!(
                "[error: {} exhausted before tool execution]",
                reason.as_str()
            ),
        );
    }
    if !run.schemas.iter().any(|schema| schema.name == name) {
        return tool_result(id, "[error: tool is not exposed by this runtime]".into());
    }

    let call = ToolCall {
        id: id.as_str().map_or_else(|| id.to_string(), str::to_owned),
        name: name.into(),
        arguments: params
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({})),
    };
    run.active_calls.fetch_add(1, Ordering::Relaxed);
    let active = ActiveCall(Arc::clone(run));
    let text = match tokio::task::spawn_blocking(move || active.execute(&call)).await {
        Ok(Ok(text)) => text,
        Ok(Err(error)) => format!("[error: {error}]"),
        Err(_) => "[error: tool worker failed]".into(),
    };
    tool_result(id, text)
}

// A client may disconnect while its blocking executor call is still running.
// Keep the reservation with the worker so shutdown observes actual completion.
struct ActiveCall(Arc<Run>);

impl ActiveCall {
    fn execute(self, call: &ToolCall) -> Result<String, ToolError> {
        self.0.executor.execute(call)
    }
}

impl Drop for ActiveCall {
    fn drop(&mut self) {
        if self.0.active_calls.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.0.calls_drained.notify_one();
        }
    }
}

fn tool_result(id: &Value, text: String) -> Response {
    let is_error = tool_result_is_error(&text);
    rpc_result(
        id,
        json!({"content": [{"type": "text", "text": text}], "isError": is_error}),
    )
}

pub(super) fn tool_result_is_error(text: &str) -> bool {
    text.trim_start()
        .as_bytes()
        .get(..6)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"[error"))
        || serde_json::from_str::<Value>(text).is_ok_and(|value| {
            value["success"] == false
                || value["ok"] == false
                || value["error_code"]
                    .as_str()
                    .is_some_and(|code| !code.is_empty())
        })
}

fn rpc_result(id: &Value, result: Value) -> Response {
    json_response(json!({"jsonrpc": "2.0", "id": id, "result": result}))
}

fn rpc_error(id: &Value, code: i32, message: &str) -> Response {
    json_response(json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}))
}

fn json_response(value: Value) -> Response {
    (
        [(header::CONTENT_TYPE, "application/json")],
        value.to_string(),
    )
        .into_response()
}

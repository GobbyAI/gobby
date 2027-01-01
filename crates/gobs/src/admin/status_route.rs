//! `GET /api/admin/status`: Python's `status_check`
//! (`src/gobby/servers/routes/admin/_health.py:412-765`).
//!
//! Until CP-WAVE5-CUT every block only Python's process holds comes from Python's own
//! status reply, fetched for the verified caller through the internal caller (coordinator
//! ruling cd29ae64). This handler computes `status`, `hook_runtime`, `postgres`,
//! `status_collection` and `response_time_ms`, and takes `generation_endpoints` and the
//! code index verification from their ports when bound. With the MCP port bound,
//! `mcp_servers` lists the hub's external servers with their live connection state and
//! keeps the reply's internal ones. Every other reply key passes through unchanged, in
//! Python's order.
//!
//! With no usable reply the body is Python's empty status, and `status_collection` lists
//! `python_backend` (ruling 3067013c): timed out when the reply missed the 2.25 s budget,
//! or failed with `Unavailable`, `BadGateway`, `Unbound`, `DaemonOwnedUnsupported` or
//! `ConfinedUnsupported` (the internal call's refusal), `NonSuccess` (a non-2xx answer) or
//! `NotJson` (a body that is not a JSON object).
//!
//! Named differences:
//! - A confined browser is refused (ruling 3067013c); Python serves it.
//! - With no reply, `server.port` is the daemon port this process knows, `memory` reports
//!   both stores unconfigured and unhealthy, `mcp_servers` lists every hub row across
//!   projects as `not_started` (ordered by name then id, the last row of a name winning,
//!   as Python's name-keyed dict does), `mcp_tools_cached` sums their tools, and Python's
//!   in-process internal registries are absent. If that hub read fails the map is empty
//!   and the count zero.
//! - `postgres.dsn_host` is the reply's (null with none). A failed postgres read reports
//!   `DatabaseError`, where Python names the exception class.
//! - `postgres.preload_libraries` is read through the definer function migration 511
//!   creates, since the runtime role cannot read that superuser-only setting itself. When
//!   that call fails the list is the reply's (`[]` when absent, not a list, or with no
//!   reply), and no error detail reaches the body.
//! - The hub reads and the Python call run concurrently under one 2.25 s deadline, each
//!   hub statement bounded to 1.0 s.

use std::collections::BTreeMap;
use std::future::{Future, poll_fn};
use std::pin::pin;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::request::Parts;
use axum::http::{HeaderMap, Method, Response, StatusCode};
use gobby_core::admission::{InternalCall, InternalCallError, OutboundRequest, Refusal};
use gobby_core::postgres_pool::Pool;
use serde_json::{Map, Value, json};
use tokio::time::{Instant, timeout, timeout_at};
use uuid::Uuid;

use super::{AdminState, Reach, STATUS, reply};
use crate::hook_runtime;
use crate::status::{
    CodeIndexVerification, ExternalMcpStatus, GenerationEndpoints, InternalMcpStatus, McpConnection,
};

const BUDGET: Duration = Duration::from_millis(2_250);
const BUDGET_SECONDS: f64 = 2.25;
const OPERATION: Duration = Duration::from_secs(1);
const REPLY_LIMIT: usize = 1 << 22;
const EXTENSIONS: [&str; 3] = ["pg_search", "pgaudit", "pgcrypto"];
const BM25_INDEXES: [&str; 2] = ["code_symbols_search_bm25", "code_content_search_bm25"];
const TASK_STATES: [&str; 7] = [
    "open",
    "in_progress",
    "blocked",
    "needs_human",
    "escalated",
    "deferred",
    "closed",
];

/// Why a collector produced nothing.
enum Miss {
    TimedOut,
    Failed(String),
}

/// One configured external MCP server.
struct McpRow {
    id: Uuid,
    name: String,
    enabled: bool,
    transport: String,
    tools: i64,
}

/// What the hub read found.
struct Hub {
    dsn_db: String,
    extensions: Map<String, Value>,
    indexes: Vec<(String, bool)>,
    /// The hub's `shared_preload_libraries`, split as Python splits it, or `None` when the
    /// reader call failed.
    preload: Option<Vec<String>>,
    /// The configured MCP rows, or `None` when that read failed.
    mcp: Option<Vec<McpRow>>,
}

pub(crate) async fn serve(state: &AdminState, parts: &Parts, reach: Reach) -> Response<Body> {
    // The front door's browser scope refuses first; this keeps the handler from ever
    // calling Python for a confined caller.
    if let Reach::Confined(_) = reach {
        return Refusal::new(StatusCode::FORBIDDEN, Some("browser_route_forbidden"))
            .into_response();
    }
    let started = std::time::Instant::now();
    let deadline = Instant::now() + BUDGET;
    let hook = hook_runtime::snapshot(&state.ctx);
    let internal = state.ctx.extension::<Arc<dyn InternalCall>>();
    let (python, hub) = join(
        python_reply(internal.as_deref().map(|call| &**call), parts, deadline),
        timeout_at(deadline, read_hub(state.pool.as_deref())),
    )
    .await;
    let hub = hub.unwrap_or(Err(Miss::TimedOut));

    let mut timed_out = Vec::new();
    let mut failed = Map::new();
    let mut body = match python {
        Ok(reply) => {
            carry_collection(reply.get("status_collection"), &mut timed_out, &mut failed);
            reply
        }
        Err(miss) => {
            record("python_backend", miss, &mut timed_out, &mut failed);
            let mcp = hub.as_ref().ok().and_then(|hub| hub.mcp.as_deref());
            defaults(state, started, mcp.unwrap_or_default())
        }
    };

    if let Some(port) = state.ctx.extension::<Arc<dyn ExternalMcpStatus>>() {
        let rows = hub.as_ref().ok().and_then(|hub| hub.mcp.as_deref());
        if rows.is_none() {
            failed.insert("mcp_servers".to_owned(), json!("DatabaseError"));
        }
        let (mut servers, external_tools) =
            mcp_servers(rows.unwrap_or_default(), Some(&port.connections()));
        let internal_tools = if let Some(internal) = state.ctx.extension::<InternalMcpStatus>() {
            let counts = (internal.0)();
            servers.extend(counts.iter().map(|(name, count)| {
                (
                    name.clone(),
                    json!({
                        "connected": true, "status": "connected", "enabled": true,
                        "transport": "internal", "health": "healthy", "consecutive_failures": 0,
                        "last_health_check": null, "response_time_ms": null, "last_error": null,
                        "internal": true, "tool_count": count,
                    }),
                )
            }));
            let count: i64 = counts.values().copied().sum();
            body.insert("internal_tools_count".to_owned(), json!(count));
            count
        } else {
            if let Some(Value::Object(previous)) = body.get("mcp_servers") {
                servers.extend(
                    previous
                        .iter()
                        .filter(|(_, row)| row["internal"] == Value::Bool(true))
                        .map(|(name, row)| (name.clone(), row.clone())),
                );
            }
            body.get("internal_tools_count")
                .and_then(Value::as_i64)
                .unwrap_or_default()
        };
        body.insert("mcp_servers".to_owned(), Value::Object(servers));
        body.insert(
            "mcp_tools_cached".to_owned(),
            json!(internal_tools.saturating_add(external_tools)),
        );
    }

    let verification_port = state.ctx.extension::<Arc<dyn CodeIndexVerification>>();
    let verification = match &verification_port {
        Some(port) => port.verification().unwrap_or(Value::Null),
        None => body
            .get("postgres")
            .and_then(|postgres| postgres.get("code_index"))
            .and_then(|code_index| code_index.get("verification"))
            .cloned()
            .unwrap_or(Value::Null),
    };
    // A verification that is not an object is no verification.
    let verification = if verification.is_object() {
        verification
    } else {
        Value::Null
    };
    if verification_port.is_some() && verification["healthy"] == Value::Bool(false) {
        let mut services = body
            .remove("degraded_services")
            .and_then(|value| match value {
                Value::Array(services) => Some(services),
                _ => None,
            })
            .unwrap_or_default();
        let service = json!("code_index_bm25");
        if !services.contains(&service) {
            services.push(service);
        }
        body.insert("degraded_services".to_owned(), Value::Array(services));
    }
    let reply_postgres = body.get("postgres").and_then(Value::as_object);
    let dsn_host = reply_postgres
        .and_then(|postgres| postgres.get("dsn_host"))
        .cloned()
        .unwrap_or(Value::Null);
    // Python's list stands in only when the hub's reader call fails.
    let reply_preload = reply_postgres
        .and_then(|postgres| postgres.get("preload_libraries"))
        .filter(|preload| preload.is_array())
        .cloned()
        .unwrap_or_else(|| json!([]));
    let postgres = match hub {
        Ok(hub) => postgres_block(hub, dsn_host, reply_preload, verification),
        Err(Miss::TimedOut) => {
            timed_out.push(json!("postgres"));
            json!({"status": "unknown", "available": null, "healthy": null,
                "error": "collector timed out"})
        }
        Err(Miss::Failed(kind)) => {
            failed.insert("postgres".to_owned(), json!(kind));
            json!({"available": false, "healthy": false, "error": kind})
        }
    };

    if let Some(port) = state.ctx.extension::<Arc<dyn GenerationEndpoints>>() {
        body.insert(
            "generation_endpoints".to_owned(),
            Value::Array(port.snapshot()),
        );
    }
    let complete = timed_out.is_empty() && failed.is_empty();
    let degraded_services = body.get("degraded_services").is_some_and(truthy);
    let (postgres_healthy, code_index_healthy) =
        if postgres.get("status") == Some(&json!("unknown")) {
            (true, true)
        } else {
            (
                postgres.get("healthy").is_some_and(truthy),
                postgres
                    .get("code_index")
                    .filter(|code_index| code_index.is_object())
                    .is_none_or(|code_index| code_index.get("healthy").is_some_and(truthy)),
            )
        };
    let healthy = !hook.is_degraded()
        && !degraded_services
        && complete
        && postgres_healthy
        && code_index_healthy;
    body.insert(
        "status".to_owned(),
        json!(if healthy { "healthy" } else { "degraded" }),
    );
    body.insert("hook_runtime".to_owned(), hook.to_json());
    body.insert(
        "response_time_ms".to_owned(),
        json!(started.elapsed().as_secs_f64() * 1000.0),
    );
    body.insert(
        "status_collection".to_owned(),
        json!({"complete": complete, "budget_seconds": BUDGET_SECONDS,
            "timed_out": timed_out, "failed": failed}),
    );
    body.insert("postgres".to_owned(), postgres);
    reply((StatusCode::OK, Value::Object(body)))
}

/// Polls both futures to completion together, without a runtime spawn.
async fn join<A: Future, B: Future>(a: A, b: B) -> (A::Output, B::Output) {
    let mut a = pin!(a);
    let mut b = pin!(b);
    let mut left = None;
    let mut right = None;
    poll_fn(|cx| {
        if left.is_none() {
            left = match a.as_mut().poll(cx) {
                Poll::Ready(value) => Some(value),
                Poll::Pending => None,
            };
        }
        if right.is_none() {
            right = match b.as_mut().poll(cx) {
                Poll::Ready(value) => Some(value),
                Poll::Pending => None,
            };
        }
        match (left.take(), right.take()) {
            (Some(left), Some(right)) => Poll::Ready((left, right)),
            (pending_left, pending_right) => {
                left = pending_left;
                right = pending_right;
                Poll::Pending
            }
        }
    })
    .await
}

/// Python's own status reply for the verified caller: no headers, no query, no body.
async fn python_reply(
    internal: Option<&dyn InternalCall>,
    parts: &Parts,
    deadline: Instant,
) -> Result<Map<String, Value>, Miss> {
    let Some(internal) = internal else {
        return Err(Miss::Failed("Unavailable".to_owned()));
    };
    let call = async {
        let outbound = OutboundRequest {
            method: Method::GET,
            path: STATUS.to_owned(),
            query: None,
            headers: HeaderMap::new(),
            body: Body::empty(),
        };
        let response = internal
            .forward(parts, outbound)
            .await
            .map_err(|error| Miss::Failed(refusal_kind(&error).to_owned()))?;
        if !response.status().is_success() {
            return Err(Miss::Failed("NonSuccess".to_owned()));
        }
        let bytes = to_bytes(response.into_body(), REPLY_LIMIT)
            .await
            .map_err(|_| Miss::Failed("BadGateway".to_owned()))?;
        match serde_json::from_slice(&bytes) {
            Ok(Value::Object(reply)) => Ok(reply),
            _ => Err(Miss::Failed("NotJson".to_owned())),
        }
    };
    timeout_at(deadline, call)
        .await
        .unwrap_or(Err(Miss::TimedOut))
}

fn refusal_kind(error: &InternalCallError) -> &'static str {
    match error {
        InternalCallError::Unbound => "Unbound",
        InternalCallError::DaemonOwnedUnsupported => "DaemonOwnedUnsupported",
        InternalCallError::ConfinedUnsupported => "ConfinedUnsupported",
        InternalCallError::Unavailable => "Unavailable",
        InternalCallError::BadGateway(_) => "BadGateway",
    }
}

/// One hub statement under its own 1.0 s bound.
async fn bounded<T, E>(operation: impl Future<Output = Result<T, E>>) -> Result<T, Miss> {
    match timeout(OPERATION, operation).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(_)) => Err(Miss::Failed("DatabaseError".to_owned())),
        Err(_) => Err(Miss::TimedOut),
    }
}

/// The postgres facts `_postgres_status_from_database` reads, then the backend-down MCP
/// rows.
async fn read_hub(pool: Option<&Pool>) -> Result<Hub, Miss> {
    let Some(pool) = pool else {
        return Err(Miss::Failed("DatabaseError".to_owned()));
    };
    let client = bounded(pool.get()).await?;
    let row = bounded(client.query_one("SELECT current_schema(), current_database()", &[])).await?;
    let schema: String = row.get(0);
    let dsn_db: String = row.get(1);
    let present: Vec<String> = bounded(client.query(
        "SELECT extname::text FROM pg_extension WHERE extname = ANY($1)",
        &[&EXTENSIONS.as_slice()],
    ))
    .await?
    .iter()
    .map(|row| row.get(0))
    .collect();
    let extensions = EXTENSIONS
        .iter()
        .map(|name| {
            let installed = present.iter().any(|found| found == name);
            ((*name).to_owned(), json!(installed))
        })
        .collect();
    let [symbols, content] = BM25_INDEXES.map(|index| format!("{schema}.{index}"));
    let row = bounded(client.query_one(
        "SELECT to_regclass($1)::text, to_regclass($2)::text",
        &[&symbols, &content],
    ))
    .await?;
    let symbols_present = row.get::<_, Option<String>>(0).is_some();
    let content_present = row.get::<_, Option<String>>(1).is_some();
    let preload = bounded(client.query_one("SELECT gobby_shared_preload_libraries()", &[]))
        .await
        .ok()
        .map(|row| split_preload(row.get::<_, Option<String>>(0).as_deref()));
    let mcp = bounded(client.query(
        "SELECT s.id, s.name, COALESCE(s.enabled, false), s.transport,
                (SELECT count(*) FROM tools t WHERE t.mcp_server_id = s.id)
         FROM mcp_servers s ORDER BY s.name, s.id",
        &[],
    ))
    .await
    .ok()
    .map(|rows| {
        rows.iter()
            .map(|row| McpRow {
                id: row.get(0),
                name: row.get(1),
                enabled: row.get(2),
                transport: row.get(3),
                tools: row.get(4),
            })
            .collect()
    });
    Ok(Hub {
        dsn_db,
        extensions,
        indexes: vec![(symbols, symbols_present), (content, content_present)],
        preload,
        mcp,
    })
}

/// `_preload_libraries`: split on commas, trim each name, drop empties.
fn split_preload(setting: Option<&str>) -> Vec<String> {
    setting
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect()
}

/// `_postgres_status_from_database` with `bm25_index_presence`, then the verification
/// `_get_postgres_dashboard_status` attaches.
fn postgres_block(hub: Hub, dsn_host: Value, reply_preload: Value, verification: Value) -> Value {
    let all_present = hub.indexes.iter().all(|(_, present)| *present);
    // A recorded verification whose `healthy` is falsy marks the code index unhealthy.
    let verified_unhealthy = verification
        .as_object()
        .is_some_and(|object| !object.is_empty() && !object.get("healthy").is_some_and(truthy));
    let indexes: Vec<Value> = hub
        .indexes
        .into_iter()
        .map(|(name, present)| {
            json!({"name": name, "state": if present { "present" } else { "missing" },
                "repaired": false, "checks": [], "error": null})
        })
        .collect();
    json!({
        "dsn_host": dsn_host,
        "dsn_db": hub.dsn_db,
        "healthy": true,
        "extensions": hub.extensions,
        "preload_libraries": hub.preload.map_or(reply_preload, |preload| json!(preload)),
        "code_index": {
            "healthy": all_present && !verified_unhealthy,
            "repair_command": "gobby postgres repair-code-index",
            "indexes": indexes,
            "verification": verification,
        },
    })
}

/// The reply's own timeouts and failures, except its postgres entry, which the native
/// collector replaces. A collection that is not an object carries nothing.
fn carry_collection(
    collection: Option<&Value>,
    timed_out: &mut Vec<Value>,
    failed: &mut Map<String, Value>,
) {
    let Some(collection) = collection.and_then(Value::as_object) else {
        return;
    };
    if let Some(entries) = collection.get("timed_out").and_then(Value::as_array) {
        timed_out.extend(
            entries
                .iter()
                .filter(|entry| entry.as_str() != Some("postgres"))
                .cloned(),
        );
    }
    if let Some(entries) = collection.get("failed").and_then(Value::as_object) {
        failed.extend(
            entries
                .iter()
                .filter(|(name, _)| name.as_str() != "postgres")
                .map(|(name, kind)| (name.clone(), kind.clone())),
        );
    }
}

fn record(name: &str, miss: Miss, timed_out: &mut Vec<Value>, failed: &mut Map<String, Value>) {
    match miss {
        Miss::TimedOut => timed_out.push(json!(name)),
        Miss::Failed(kind) => {
            failed.insert(name.to_owned(), json!(kind));
        }
    }
}

/// Python's empty status, in `status_check`'s key order. The computed keys are set
/// after, in place.
fn defaults(state: &AdminState, started: std::time::Instant, mcp: &[McpRow]) -> Map<String, Value> {
    let test_mode = state
        .ctx
        .config_epoch()
        .active_values
        .get("test_mode")
        .and_then(Value::as_bool)
        == Some(true);
    let (servers, tools) = mcp_servers(mcp, None);
    let mut tasks = Map::new();
    for task_state in TASK_STATES {
        tasks.insert(task_state.to_owned(), json!(0));
    }
    tasks.insert("ready_unblocked".to_owned(), json!(0));
    tasks.insert("closed_24h".to_owned(), json!(0));
    let body = json!({
        "status": "degraded",
        "degraded_services": [],
        "dev_mode": false,
        "project_id": null,
        "server": {
            "port": state.port,
            "test_mode": test_mode,
            "running": true,
            "uptime_seconds": state.started.elapsed().as_secs_f64(),
        },
        "daemon": null,
        "process": null,
        "background_tasks": {"active": 0, "total": 0, "completed": 0, "failed": 0},
        "mcp_servers": servers,
        "internal_tools_count": 0,
        "mcp_tools_cached": tools,
        "sessions": {"active": 0, "paused": 0, "waiting": 0, "idle": 0,
            "awaiting_handoff": 0, "total": 0},
        "tasks": tasks,
        "memory": {
            "count": 0,
            "by_type": {},
            "recent_count": 0,
            "qdrant": {"configured": false, "healthy": false},
            "falkordb": {"configured": false, "installed": false, "healthy": false,
                "url": null},
        },
        "skills": {"total": 0},
        "pipelines": {"running": 0, "waiting_approval": 0, "completed": 0, "failed": 0,
            "total": 0},
        "provider_models": {},
        "generation_endpoints": [],
        "database": {},
        "system_services": {},
        "agents": {"running": 0},
        "fd_usage": {},
        "db_size_bytes": null,
        "last_shutdown": null,
        "hook_runtime": null,
        "response_time_ms": started.elapsed().as_secs_f64() * 1000.0,
        "status_collection": null,
    });
    match body {
        Value::Object(body) => body,
        _ => Map::new(),
    }
}

/// The `mcp_servers` rows and the sum of their tools. `connections` is `None` without the port.
fn mcp_servers(
    rows: &[McpRow],
    connections: Option<&BTreeMap<Uuid, McpConnection>>,
) -> (Map<String, Value>, i64) {
    let mut servers = Map::new();
    for row in rows {
        let connection = connections.and_then(|live| live.get(&row.id)).copied();
        let (status, health) = match (connections, connection) {
            (None, _) => ("not_started", None),
            _ if !row.enabled => ("disabled", None),
            (_, None) => ("pending", Some("unknown")),
            (_, Some(live)) => (live.state(), Some(live.health())),
        };
        let live = connection.filter(|_| row.enabled).unwrap_or_default();
        servers.insert(
            row.name.clone(),
            json!({
                "connected": live.connected, "status": status, "enabled": row.enabled,
                "transport": row.transport, "health": health,
                "consecutive_failures": live.failed_connects,
                "last_health_check": null, "response_time_ms": null, "last_error": null,
                "tool_count": row.tools,
            }),
        );
    }
    (servers, rows.iter().map(|row| row.tools).sum())
}

/// Python's truthiness of a JSON value.
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64() != Some(0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(fields) => !fields.is_empty(),
    }
}

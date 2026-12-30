//! `get_session_messages` and the rendered `GET /api/sessions/{id}/messages`, ported from
//! `_messages.py` and `routes/sessions/messages.py`.
//!
//! Every refusal (caller, scope, machine) is decided from the call and the session row
//! before any transcript path is opened.

use std::io;
use std::time::Instant;

use axum::body::Body;
use axum::extract::{Path as RoutePath, Request, State};
use axum::http::{Response, StatusCode};
use gobby_core::admission::{self, Admission, Caller, query_pairs};
use gobby_core::family::ConfigEpoch;
use gobby_core::machine::read_machine_id_from_home;
use gobby_core::mcp::{ToolCaller, ToolContext, ToolError};
use gobby_core::postgres_pool::{Pool, TransactionError};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::SESSIONS;
use crate::browser::{MESSAGES, session_read};
use crate::family::{SessionServices, SessionsHost};
use crate::mcp::{Transcripts, context_project, failed};
use crate::model::SessionRow;
use crate::owner::{OwnerMessages, http_answer, remote_owned};
use crate::refs::{python_uuid, resolve_session_ref};
use crate::rendered::{Snapshot, empty, require_local};
use crate::transcript_service::{RENDERED_LIMIT_MAX, TranscriptHost};
use crate::transcript_store::literal_row;
use crate::transcripts::window::{WindowOrder, WindowRequest, WindowResult};

/// The refusal for a call that reached the handler without a verified caller, which no
/// production ingress delivers (ruling C).
const NO_CALLER: &str = "Session messages require authenticated request context";
pub(crate) const NO_READER: &str = "Transcript reader not available";
const FLAT_ROW_LIMIT: i64 = 500;

#[derive(Deserialize, JsonSchema)]
pub struct MessageArgs {
    pub session_id: String,
    #[serde(default = "default_limit")]
    pub limit: i64,
    #[serde(default)]
    pub offset: i64,
    #[serde(default = "default_full_content")]
    pub full_content: bool,
}

fn default_limit() -> i64 {
    50
}

pub(crate) fn default_full_content() -> bool {
    true
}

/// Python's error envelope.
pub(crate) fn refused(error: impl Into<String>) -> Value {
    json!({"success": false, "error": error.into()})
}

/// The typed refusal for a call without a verified caller; every caller class reads on.
pub(crate) fn caller_refusal(ctx: &ToolContext) -> Option<Value> {
    match &ctx.caller {
        None => Some(json!({
            "success": false,
            "error_code": "forbidden",
            "error": NO_CALLER,
        })),
        Some(
            ToolCaller::ApiKey { .. }
            | ToolCaller::Browser { .. }
            | ToolCaller::Session { .. }
            | ToolCaller::Agent { .. }
            | ToolCaller::DaemonOwned { .. },
        ) => None,
    }
}

/// This machine's identity: the daemon home's `machine_id` file when the family runs,
/// else the dispatch context's.
pub(crate) fn local_machine(ctx: &ToolContext) -> Option<Uuid> {
    let text = match SESSIONS.services() {
        Some(services) => read_machine_id_from_home(services.home()).ok(),
        None => ctx.machine_id.clone(),
    };
    text.and_then(|machine| python_uuid(machine.trim()))
}

/// Resolve a tool's session reference to its id. `Err` carries Python's envelope.
pub(crate) async fn tool_ref(
    pool: &Pool,
    ctx: &ToolContext,
    reference: &str,
) -> Result<Result<Uuid, Value>, ToolError> {
    let project = context_project(ctx)?;
    let resolved = pool
        .transaction(None, async |tx| {
            resolve_session_ref(tx, reference, project).await
        })
        .await
        .map_err(failed)?;
    Ok(resolved
        .or_python_error(reference, project)
        .map_err(refused))
}

/// Resolve a tool's session reference to its row. `Err` carries Python's envelope;
/// `Ok(None)` is a session that no longer exists.
pub(crate) async fn tool_row(
    pool: &Pool,
    ctx: &ToolContext,
    reference: &str,
) -> Result<Result<Option<SessionRow>, Value>, ToolError> {
    match tool_ref(pool, ctx, reference).await? {
        Ok(id) => literal_row(pool, id).await.map(Ok).map_err(failed),
        Err(envelope) => Ok(Err(envelope)),
    }
}

/// Open `row`'s snapshot and render one window under a shared blocking permit.
async fn read_window(
    host: &TranscriptHost,
    config: Option<&ConfigEpoch>,
    row: SessionRow,
    request: WindowRequest,
) -> io::Result<WindowResult> {
    let (live, archive) = (host.transcript_roots(config), host.archive_root(config));
    host.blocking(move || match Snapshot::open(&row, &live, &archive)? {
        Some(snapshot) => snapshot.window(request),
        None => Ok(empty()),
    })
    .await?
}

fn clamp(limit: i64) -> i64 {
    limit.clamp(1, RENDERED_LIMIT_MAX)
}

fn request(order: WindowOrder, limit: i64, offset: i64) -> WindowRequest {
    WindowRequest {
        order,
        offset: usize::try_from(offset.max(0)).unwrap_or(usize::MAX),
        limit: usize::try_from(limit).unwrap_or(0),
        max_span: None,
    }
}

pub(crate) async fn get_session_messages(
    transcripts: Transcripts,
    ctx: ToolContext,
    args: MessageArgs,
) -> Result<Value, ToolError> {
    if let Some(refusal) = caller_refusal(&ctx) {
        return Ok(refusal);
    }
    let row = match tool_row(&transcripts.pool, &ctx, &args.session_id).await? {
        Ok(row) => row,
        Err(envelope) => return Ok(envelope),
    };
    let limit = clamp(args.limit);
    let window = match row {
        None => empty(),
        Some(row) => {
            if let Err(error) = require_local(&row, local_machine(&ctx)) {
                return Ok(refused(error));
            }
            let (host, config) = transcripts.host().ok_or_else(|| failed(NO_READER))?;
            let request = request(WindowOrder::Head, limit, args.offset);
            match read_window(&host, config.as_ref(), row, request).await {
                Ok(window) => window,
                Err(error) => return Ok(refused(error.to_string())),
            }
        }
    };
    Ok(json!({
        "messages": window.groups,
        "total_count": window.total_groups,
        "returned_count": window.returned_count,
        "limit": limit,
        "offset": args.offset,
        "truncated": false,
    }))
}

struct MessageQuery {
    limit: i64,
    offset: i64,
    order: WindowOrder,
    flat: bool,
    role: Option<String>,
}

impl MessageQuery {
    /// FastAPI's reading of the query: the last value of each name, `limit` and `offset`
    /// integers defaulting to 100 and 0, `order` `head` or `tail`. `None` is its 422.
    fn parse(raw: Option<&str>) -> Option<Self> {
        let pairs = query_pairs(raw.unwrap_or_default());
        let last = |name: &str| {
            pairs
                .iter()
                .rev()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.as_str())
        };
        let flat = last("flat") == Some("true");
        let role = match (flat, last("role")) {
            (true, Some(role @ ("user" | "assistant" | "tool"))) => Some(role.to_owned()),
            (true, Some(_)) => return None,
            _ => None,
        };
        Some(Self {
            limit: last("limit").map_or(Some(100), |value| value.parse().ok())?,
            offset: last("offset").map_or(Some(0), |value| value.parse().ok())?,
            order: match last("order") {
                None | Some("head") => WindowOrder::Head,
                Some("tail") => WindowOrder::Tail,
                Some(_) => return None,
            },
            flat,
            role,
        })
    }
}

async fn read_flat_window(
    host: &TranscriptHost,
    config: &ConfigEpoch,
    row: SessionRow,
    query: MessageQuery,
) -> io::Result<(Vec<Value>, usize)> {
    let limit = query.limit.clamp(0, FLAT_ROW_LIMIT) as usize;
    let offset = usize::try_from(query.offset.max(0)).unwrap_or(usize::MAX);
    let (live, archive) = (
        host.transcript_roots(Some(config)),
        host.archive_root(Some(config)),
    );
    host.blocking(move || match Snapshot::open(&row, &live, &archive)? {
        Some(snapshot) => snapshot.flat_window(limit, offset, query.role.as_deref()),
        None => Ok((Vec::new(), 0)),
    })
    .await?
}

fn flat_reply(rows: Vec<Value>, total_count: usize) -> Response<Body> {
    json_response(
        StatusCode::OK,
        &json!({"status": "success", "format": "flat", "messages": rows, "total_count": total_count}),
    )
}

/// The native routes claim the rendered GET for every caller, a confined browser included.
pub(crate) fn claims(parts: &axum::http::request::Parts) -> bool {
    session_read(&parts.method, parts.uri.path(), MESSAGES).is_some()
}

fn detail(status: StatusCode, message: &str) -> Response<Body> {
    json_response(status, &json!({"detail": message}))
}

fn json_response(status: StatusCode, body: &Value) -> Response<Body> {
    Response::builder()
        .status(status)
        .header(axum::http::header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap_or_else(|_| Response::new(Body::empty()))
}

fn internal_error() -> Response<Body> {
    detail(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error")
}

/// `GET /api/sessions/{session_id}/messages`.
pub(crate) async fn rendered<S: SessionsHost>(
    State(host): State<S>,
    RoutePath(session_id): RoutePath<String>,
    http_request: Request,
) -> Response<Body> {
    let started = Instant::now();
    let (parts, _) = http_request.into_parts();
    let Some(services) = host.session_services() else {
        return detail(StatusCode::SERVICE_UNAVAILABLE, NO_READER);
    };
    let Some(query) = MessageQuery::parse(parts.uri.query()) else {
        return detail(StatusCode::UNPROCESSABLE_ENTITY, "Invalid query");
    };
    let confined = matches!(
        admission::of(&parts),
        Admission::Admitted(Caller::BrowserConfined(_))
    );
    // A row outside a confined caller's project, or no row, reads as 404 to that caller;
    // the unconfined caller reads a missing session as an empty window, as Python does.
    let scoped = admission::scoped_get(&parts, || async {
        let row = match python_uuid(&session_id) {
            Some(id) => literal_row(services.pool(), id).await?,
            None => None,
        };
        let project = row.as_ref().map(|row| row.project_id.to_string());
        // An object with no project is visible to every caller, so a missing row is no object.
        let found = row.is_some() || !confined;
        Ok::<_, TransactionError>(found.then_some((row, project)))
    })
    .await;
    let row = match scoped {
        Ok(scoped) => scoped.get().clone(),
        // Python's own 404 detail for a session the caller cannot see.
        Err(refusal) if refusal.status == StatusCode::NOT_FOUND => {
            return detail(StatusCode::NOT_FOUND, "Session not found");
        }
        Err(refusal) => return refusal.into_response(),
    };
    let limit = clamp(query.limit);
    let order = query.order;
    let window = match row {
        None if query.flat => return flat_reply(Vec::new(), 0),
        None => empty(),
        Some(row) => {
            let local = home_machine(&services);
            // The owning machine answers for its session; nothing is read here.
            if remote_owned(&row, local) {
                let request = OwnerMessages {
                    machine_id: row.machine_id,
                    session_id: row.id,
                    query: parts.uri.query().unwrap_or_default().to_owned(),
                };
                let reply = match services.owner_channel() {
                    Some(channel) => Some(channel.session_messages(request).await),
                    None => None,
                };
                let (status, body) = http_answer(reply, &row);
                return json_response(status, &body);
            }
            if let Err(error) = require_local(&row, local) {
                return detail(StatusCode::FORBIDDEN, &error);
            }
            let Some(host) = services.transcripts() else {
                return detail(StatusCode::SERVICE_UNAVAILABLE, NO_READER);
            };
            let config = services.config_epoch();
            if query.flat {
                return match read_flat_window(&host, &config, row, query).await {
                    Ok((rows, total_count)) => flat_reply(rows, total_count),
                    Err(_) => internal_error(),
                };
            }
            let request = request(order, limit, query.offset);
            match read_window(&host, Some(&config), row, request).await {
                Ok(window) => window,
                Err(_) => return internal_error(),
            }
        }
    };
    json_response(
        StatusCode::OK,
        &json!({
            "status": "success",
            "messages": window.groups,
            "total_count": window.parsed_message_count,
            "rendered_count": window.total_groups,
            "returned_count": window.returned_count,
            "degraded": window.degraded,
            "degraded_reason": window.degraded_reason,
            "order": match order {
                WindowOrder::Head => "head",
                WindowOrder::Tail => "tail",
            },
            "response_time_ms": started.elapsed().as_secs_f64() * 1000.0,
            "format": "rendered",
        }),
    )
}

fn home_machine(services: &SessionServices) -> Option<Uuid> {
    read_machine_id_from_home(services.home())
        .ok()
        .and_then(|machine| python_uuid(machine.trim()))
}

use std::sync::Arc;

use axum::{
    Extension, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use gobby_core::admission::Admission;
use gobby_terminals::{
    inventory,
    inventory::{
        ALL_STATES, DEFAULT_STATES, InventoryPage, InventoryQuery, encode_page, item,
        owned_machine, parse_state,
    },
    repository::{Backend, Terminal},
    ws::{TerminalHandle, TerminalLease},
    ws_protocol::{
        TERMINAL_LIST_DEFAULT_PAGE_SIZE, TERMINAL_LIST_MAX_PAGE_SIZE, parse_list_cursor,
    },
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::{super::health::json_response, FrontDoorState};

mod pane_wakes;

pub(super) const RESET_WAKES_PATH: &str = "/api/terminals/reset-wakes";

pub(super) fn router() -> Router<FrontDoorState> {
    Router::new()
        .route("/api/terminals", get(list))
        .route(
            "/api/terminals/{terminal_id}",
            get(detail).patch(pane_wakes::set),
        )
        .route(RESET_WAKES_PATH, post(pane_wakes::reset))
}

#[derive(Deserialize)]
struct ListQuery {
    project_id: Option<Uuid>,
    states: Option<String>,
    backend: Option<String>,
    cursor: Option<String>,
    limit: Option<i64>,
}

/// An error answer, boxed so each handler's `Result` stays small.
struct Refusal(Box<Response>);

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        *self.0
    }
}

fn error(status: StatusCode, detail: &str) -> Refusal {
    Refusal(Box::new(json_response(
        status,
        json!({"detail": detail}),
        false,
    )))
}

fn unavailable() -> Refusal {
    error(
        StatusCode::SERVICE_UNAVAILABLE,
        "terminal manager unavailable",
    )
}

async fn access(
    state: &FrontDoorState,
    admission: &Admission,
) -> Result<(Arc<TerminalLease>, Uuid), Refusal> {
    let Admission::Admitted(caller) = admission else {
        return Err(error(StatusCode::UNAUTHORIZED, "Authentication required"));
    };
    let lease = state
        .context
        .extension::<TerminalHandle>()
        .and_then(|handle| handle.current())
        .ok_or_else(unavailable)?;
    let machine = owned_machine(&state.context, &lease, caller)
        .await
        .map_err(|code| match code {
            "machine_not_owned" | "machine_not_found" => {
                error(StatusCode::NOT_FOUND, "terminal not found")
            }
            _ => unavailable(),
        })?;
    Ok((lease, machine))
}

fn project_visible(admission: &Admission, project: Uuid) -> bool {
    match admission {
        Admission::Admitted(caller) => inventory::project_visible(caller, project),
        Admission::Rejected(_) | Admission::Unauthenticated => false,
    }
}

async fn list(
    State(state): State<FrontDoorState>,
    Extension(admission): Extension<Admission>,
    Query(query): Query<ListQuery>,
) -> Result<Response, Refusal> {
    let project = query
        .project_id
        .ok_or_else(|| error(StatusCode::UNPROCESSABLE_ENTITY, "project_id is required"))?;
    let cursor = query.cursor.map(Value::String);
    let before = parse_list_cursor(cursor.as_ref())
        .map_err(|_| error(StatusCode::BAD_REQUEST, "invalid cursor"))?;
    let (lease, machine) = access(&state, &admission).await?;
    if !project_visible(&admission, project) {
        return Err(error(StatusCode::NOT_FOUND, "terminal not found"));
    }
    let snapshot = before.is_none().then(|| lease.inventory_snapshot());
    let states = match query.states.as_deref() {
        Some("all") => ALL_STATES.to_vec(),
        Some(csv) if csv.split(',').any(|state| !state.trim().is_empty()) => csv
            .split(',')
            .filter_map(|state| parse_state(state.trim()))
            .collect(),
        _ => DEFAULT_STATES.to_vec(),
    };
    let limit = query
        .limit
        .unwrap_or(TERMINAL_LIST_DEFAULT_PAGE_SIZE as i64)
        .clamp(1, TERMINAL_LIST_MAX_PAGE_SIZE as i64) as usize;
    let page = match query.backend.as_deref() {
        None | Some("native") => lease
            .effects()
            .inventory(InventoryQuery {
                machine,
                projects: Some(vec![project]),
                states,
                backend: query.backend.map(|_| Backend::Native),
                before,
                limit,
            })
            .await
            .map_err(|_| unavailable())?,
        Some(_) => InventoryPage::default(),
    };
    encode_page(Some(&lease), &page, snapshot.as_ref(), &Map::new(), true)
        .await
        .map(|body| json_response(StatusCode::OK, body, false))
        .map_err(|_| error(StatusCode::PAYLOAD_TOO_LARGE, "terminal_page_too_large"))
}

async fn detail(
    State(state): State<FrontDoorState>,
    Extension(admission): Extension<Admission>,
    Path(raw_id): Path<String>,
) -> Result<Response, Refusal> {
    let (lease, row) = visible_terminal(&state, &admission, &raw_id).await?;
    let mut body = item(&lease, &row, true).await;
    if let Some(pool) = state.context.serve_pool()
        && let Some(no_wakes) = pane_wakes::read(&pool, &row).await?
        && let Some(fields) = body.as_object_mut()
    {
        fields.insert("no_wakes".into(), Value::Bool(no_wakes));
    }
    Ok(json_response(StatusCode::OK, body, false))
}

async fn visible_terminal(
    state: &FrontDoorState,
    admission: &Admission,
    raw_id: &str,
) -> Result<(Arc<TerminalLease>, Terminal), Refusal> {
    let id = Uuid::parse_str(raw_id)
        .map_err(|_| error(StatusCode::BAD_REQUEST, "invalid terminal id"))?;
    let (lease, machine) = access(state, admission).await?;
    let row = lease
        .effects()
        .terminal(id)
        .await
        .map_err(|_| unavailable())?
        .filter(|row| row.machine_id == machine && project_visible(admission, row.project_id))
        .ok_or_else(|| error(StatusCode::NOT_FOUND, "terminal not found"))?;
    Ok((lease, row))
}

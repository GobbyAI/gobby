use axum::{
    Extension, Json,
    extract::{Path, State},
    http::StatusCode,
    response::Response,
};
use gobby_core::{
    admission::{Admission, Caller},
    postgres_pool::Pool,
};
use gobby_terminals::repository::Terminal;
use serde::Deserialize;
use serde_json::json;

use super::{FrontDoorState, Refusal, access, error, json_response, unavailable, visible_terminal};
use crate::wake_host::LIVE_SPAWNED_TERMINAL;

#[derive(Deserialize)]
pub(super) struct SetPolicy {
    no_wakes: bool,
}

fn operator(admission: &Admission) -> Result<(), Refusal> {
    match admission {
        Admission::Admitted(Caller::ApiKey { .. } | Caller::Browser { .. }) => Ok(()),
        Admission::Admitted(_) => Err(error(StatusCode::FORBIDDEN, "Operator access required")),
        Admission::Rejected(_) | Admission::Unauthenticated => {
            Err(error(StatusCode::UNAUTHORIZED, "Authentication required"))
        }
    }
}

pub(super) async fn read(pool: &Pool, terminal: &Terminal) -> Result<Option<bool>, Refusal> {
    let conn = pool.get().await.map_err(|_| unavailable())?;
    let row = conn
        .query_opt(
            &format!(
                "SELECT p.no_wakes
                 FROM workspace_panes p
                 JOIN workspace_tabs t ON t.id = p.tab_id
                 JOIN workspaces w ON w.id = t.workspace_id
                 JOIN terminals terminal ON terminal.id = p.terminal_id
                 WHERE terminal.id = $1 AND terminal.machine_id = $2 AND w.machine_id = $2
                   AND terminal.project_id = $3 AND t.project_id = $3
                   AND NOT {LIVE_SPAWNED_TERMINAL}"
            ),
            &[&terminal.id, &terminal.machine_id, &terminal.project_id],
        )
        .await
        .map_err(|_| unavailable())?;
    row.map(|row| row.try_get(0))
        .transpose()
        .map_err(|_| unavailable())
}

pub(super) async fn set(
    State(state): State<FrontDoorState>,
    Extension(admission): Extension<Admission>,
    Path(raw_id): Path<String>,
    Json(policy): Json<SetPolicy>,
) -> Result<Response, Refusal> {
    operator(&admission)?;
    let (_, terminal) = visible_terminal(&state, &admission, &raw_id).await?;
    let pool = state.context.serve_pool().ok_or_else(unavailable)?;
    let row = pool
        .transaction(None, async |txn| {
            txn.query_opt(
                &format!(
                    "UPDATE workspace_panes p SET no_wakes = $4
                     FROM workspace_tabs t, workspaces w, terminals terminal
                     WHERE p.tab_id = t.id AND t.workspace_id = w.id
                       AND terminal.id = p.terminal_id AND terminal.id = $1
                       AND terminal.machine_id = $2 AND w.machine_id = $2
                       AND terminal.project_id = $3 AND t.project_id = $3
                       AND NOT {LIVE_SPAWNED_TERMINAL}
                     RETURNING p.no_wakes"
                ),
                &[
                    &terminal.id,
                    &terminal.machine_id,
                    &terminal.project_id,
                    &policy.no_wakes,
                ],
            )
            .await
        })
        .await
        .map_err(|_| unavailable())?
        .ok_or_else(|| {
            error(
                StatusCode::NOT_FOUND,
                "terminal has no eligible workspace pane",
            )
        })?;
    let no_wakes: bool = row.try_get(0).map_err(|_| unavailable())?;
    Ok(json_response(
        StatusCode::OK,
        json!({ "no_wakes": no_wakes }),
        false,
    ))
}

pub(super) async fn reset(
    State(state): State<FrontDoorState>,
    Extension(admission): Extension<Admission>,
) -> Result<Response, Refusal> {
    operator(&admission)?;
    let (_, machine) = access(&state, &admission).await?;
    let pool = state.context.serve_pool().ok_or_else(unavailable)?;
    let cleared = pool
        .transaction(None, async |txn| {
            txn.execute(
                "UPDATE workspace_panes p SET no_wakes = false
                 FROM workspace_tabs t, workspaces w
                 WHERE p.tab_id = t.id AND t.workspace_id = w.id AND w.machine_id = $1
                   AND p.no_wakes",
                &[&machine],
            )
            .await
        })
        .await
        .map_err(|_| unavailable())?;
    Ok(json_response(
        StatusCode::OK,
        json!({ "cleared": cleared }),
        false,
    ))
}

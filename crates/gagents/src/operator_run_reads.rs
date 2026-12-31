//! Operator-only run inventory, detail, and aggregate projections.

use std::{borrow::Cow, collections::HashMap, path::Path};

use axum::{
    body::Body,
    http::{Response, StatusCode},
};
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_sessions::refs::resolve_session_ref;
use gobby_workflows::{
    engine::step_reads::inspect_step_instance, registry::evaluate_installed_agent,
};
use serde_json::json;
use uuid::Uuid;

use crate::{run_list_route, running_route};

type Query<'a> = HashMap<Cow<'a, str>, Cow<'a, str>>;

fn query_params(query: Option<&str>) -> Query<'_> {
    form_urlencoded::parse(query.unwrap_or_default().as_bytes()).collect()
}

fn parent_session(params: &Query<'_>) -> Result<Option<Uuid>, uuid::Error> {
    params
        .get("session_id")
        .filter(|id| !id.is_empty())
        .map(|id| Uuid::parse_str(id))
        .transpose()
}

fn failure(status: StatusCode, detail: &str) -> Response<Body> {
    run_list_route::respond((status, json!({"detail": detail})))
}

fn internal_error() -> Response<Body> {
    failure(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error")
}

pub(crate) async fn list(pool: &Pool, home: &Path, query: Option<&str>) -> Response<Body> {
    let params = query_params(query);
    let Ok(parent) = parent_session(&params) else {
        return failure(StatusCode::BAD_REQUEST, "session_id must be a UUID");
    };
    let limit = params
        .get("limit")
        .map_or(Ok(20_i64), |value| value.parse());
    let Ok(limit) = limit else {
        return failure(StatusCode::BAD_REQUEST, "limit must be an integer");
    };
    if limit < 0 {
        return internal_error();
    }
    let status = params
        .get("status")
        .map(Cow::as_ref)
        .filter(|value| !value.is_empty());
    let oldest_first = parent.is_none() && status == Some("running");
    let runs = pool
        .read_snapshot(async |tx| {
            let ids = tx
                .query(
                    "SELECT id FROM agent_runs
             WHERE ($1::uuid IS NULL OR parent_session_id = $1)
               AND ($2::text IS NULL OR status = $2)
             ORDER BY CASE WHEN $3 THEN started_at END ASC,
                      CASE WHEN $3 THEN id END ASC,
                      created_at DESC, id DESC LIMIT $4",
                    &[&parent, &status, &oldest_first, &limit],
                )
                .await?
                .iter()
                .map(|row| row.try_get(0))
                .collect::<Result<Vec<Uuid>, _>>()?;
            running_route::full_runs(tx, &ids).await
        })
        .await;
    if let Ok(runs) = runs
        && let Some(runs) = run_list_route::with_sandbox(runs, home.to_path_buf()).await
    {
        return run_list_route::respond((
            StatusCode::OK,
            json!({
                "status": "success", "count": runs.len(), "runs": runs,
            }),
        ));
    }
    internal_error()
}

pub(crate) async fn detail(pool: &Pool, home: &Path, query: Option<&str>) -> Response<Body> {
    let params = query_params(query);
    let Some(reference) = params
        .get("run_ref")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
    else {
        return failure(
            StatusCode::BAD_REQUEST,
            "Agent run reference cannot be empty",
        );
    };
    let matches = pool.read_snapshot(async |tx| {
        let mut ids = Vec::new();
        if reference.len() == 36 && let Ok(id) = Uuid::parse_str(reference)
            && tx.query_opt("SELECT id FROM agent_runs WHERE id = $1", &[&id]).await?.is_some()
        {
            ids.push(id);
        } else {
            // LIKE metacharacters in a run reference must match literally.
            let pattern = format!("{}%", reference.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_"));
            ids = tx.query("SELECT id FROM agent_runs WHERE id::text LIKE $1 ESCAPE '\\' ORDER BY id LIMIT 5", &[&pattern])
                .await?.iter().map(|row| row.try_get(0)).collect::<Result<_, _>>()?;
        }
        let runs = if ids.len() == 1 { running_route::full_runs(tx, &ids).await? } else { Vec::new() };
        Ok::<_, TransactionError>((ids, runs))
    }).await;
    let Ok((ids, runs)) = matches else {
        return internal_error();
    };
    match ids.len() {
        0 => failure(StatusCode::NOT_FOUND, "Agent run not found"),
        1 => {
            let Some(run) = running_route::with_sandbox(runs, home.to_path_buf(), true)
                .await
                .and_then(|mut rows| rows.pop())
            else {
                return internal_error();
            };
            run_list_route::respond((StatusCode::OK, json!({"run": run})))
        }
        _ => run_list_route::respond((StatusCode::CONFLICT, json!({"matches": ids}))),
    }
}

pub(crate) async fn stats(pool: &Pool, query: Option<&str>) -> Response<Body> {
    let params = query_params(query);
    let Ok(parent) = parent_session(&params) else {
        return failure(StatusCode::BAD_REQUEST, "session_id must be a UUID");
    };
    let counts = pool
        .read_snapshot(async |tx| {
            if let Some(parent) = parent {
                let row = tx
                    .query_one(
                        "SELECT count(*) FROM agent_runs WHERE parent_session_id = $1",
                        &[&parent],
                    )
                    .await?;
                return Ok::<_, TransactionError>(json!({"total": row.try_get::<_, i64>(0)?}));
            }
            let row = tx.query_one(
            "SELECT count(*), sum((status = 'running')::int), sum((status = 'pending')::int),
                    sum((status = 'success')::int), sum((status = 'error')::int),
                    sum((status = 'timeout')::int), sum((status = 'cancelled')::int)
             FROM agent_runs", &[],
        ).await?;
            let mut counts = json!({"total": row.try_get::<_, i64>(0)?});
            for (index, status) in [
                "running",
                "pending",
                "success",
                "error",
                "timeout",
                "cancelled",
            ]
            .into_iter()
            .enumerate()
            {
                counts[status] = json!(row.try_get::<_, Option<i64>>(index + 1)?);
            }
            Ok(counts)
        })
        .await;
    match counts {
        Ok(counts) => run_list_route::respond((StatusCode::OK, counts)),
        Err(_) => internal_error(),
    }
}

pub(crate) async fn steps(pool: &Pool, query: Option<&str>) -> Response<Body> {
    let params = query_params(query);
    let project = params
        .get("project_id")
        .map(|value| Uuid::parse_str(value))
        .transpose();
    let Ok(project) = project else {
        return failure(StatusCode::BAD_REQUEST, "project_id must be a UUID");
    };
    let result = pool
        .read_snapshot(async |tx| {
            let session = if let Some(reference) =
                params.get("session_id").filter(|value| !value.is_empty())
            {
                match resolve_session_ref(tx, reference, project)
                    .await?
                    .or_python_error(reference, project)
                {
                    Ok(session) => session,
                    Err(message) => return Ok(failure(StatusCode::NOT_FOUND, &message)),
                }
            } else {
                let row = tx
                    .query_opt(
                        "SELECT id FROM sessions WHERE status = 'active' AND source <> 'system'
                   AND ($1::uuid IS NULL OR project_id = $1)
                 ORDER BY updated_at DESC, id DESC LIMIT 1",
                        &[&project],
                    )
                    .await?;
                let Some(row) = row else {
                    return Ok(failure(
                        StatusCode::NOT_FOUND,
                        "No active session found. Specify --session.",
                    ));
                };
                row.try_get(0)?
            };
            let body = inspect_step_instance(tx, session).await?;
            Ok::<_, TransactionError>(run_list_route::respond((StatusCode::OK, body)))
        })
        .await;
    result.unwrap_or_else(|_| internal_error())
}

pub(crate) async fn check(pool: &Pool, query: Option<&str>) -> Response<Body> {
    let params = query_params(query);
    let Some(name) = params.get("name").filter(|name| !name.is_empty()) else {
        return failure(StatusCode::BAD_REQUEST, "Agent name is required");
    };
    let Ok(project) = params
        .get("project_id")
        .map(|value| Uuid::parse_str(value))
        .transpose()
    else {
        return failure(StatusCode::BAD_REQUEST, "project_id must be a UUID");
    };
    match evaluate_installed_agent(pool, name, project).await {
        Ok(body) => run_list_route::respond((StatusCode::OK, body)),
        Err(_) => internal_error(),
    }
}

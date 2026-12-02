use std::path::Path;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use gobby_code::node::{NodeScope, hub::HubScope, hub::family_search};
use gobby_core::bootstrap::postgres_database_url_from_bootstrap_file;
use gobby_core::family::FamilyContext;
use gobby_core::grant::deployment_token;
use gobby_core::machine::read_machine_id_from_home;
use serde_json::{Map, Value, json};
use url::form_urlencoded;

use super::{detail, graph_failure};

pub(super) async fn serve(context: &FamilyContext, query: Option<&str>) -> Response {
    match search(context, query).await {
        Ok(body) => Json(body).into_response(),
        Err(response) => response,
    }
}

async fn search(context: &FamilyContext, query: Option<&str>) -> Result<Value, Response> {
    let args = SearchArgs::parse(query.unwrap_or_default())?;
    let unavailable = || {
        detail(
            StatusCode::SERVICE_UNAVAILABLE,
            "Code indexer not available",
        )
    };
    let pool = context.serve_pool().ok_or_else(unavailable)?;
    let active = gobby_runtime::config::active_state(&pool, &deployment_token(context.home()))
        .await
        .map_err(|_| graph_failure("read published configuration"))?
        .ok_or_else(unavailable)?;
    if !active_flag(&active.document.active_values, "code_index.enabled")? {
        return Err(unavailable());
    }

    let project = args
        .project_id
        .filter(|project| !project.is_empty())
        .ok_or_else(|| detail(StatusCode::BAD_REQUEST, "project_id is required"))?;
    let limit = args.limit.ok_or_else(|| graph_failure("search limit"))?;
    let home = context.home().to_path_buf();
    let (machine_id, database_url) = tokio::task::spawn_blocking(move || read_hub_identity(&home))
        .await
        .map_err(|_| graph_failure("join hub identity reader"))??;
    let selector = {
        let client = pool
            .get()
            .await
            .map_err(|_| graph_failure("get serve connection"))?;
        client
            .query_one(
                "SELECT $2::text::uuid::text, (
                    SELECT root_path FROM code_indexed_project_states
                    WHERE machine_id = $1::text::uuid AND project_id = $2::text::uuid
                )",
                &[&machine_id, &project],
            )
            .await
            .map_err(|_| graph_failure("read hub project selector"))?
    };
    let root: Option<String> = selector
        .try_get(1)
        .map_err(|_| graph_failure("read hub project root"))?;
    let Some(root) = root else {
        return Ok(json!({"results": []}));
    };
    let scope = HubScope {
        machine_id,
        project_id: selector
            .try_get(0)
            .map_err(|_| graph_failure("read hub project id"))?,
        database_url,
        overlay_project_id: None,
    };
    let project = NodeScope {
        root,
        parent_root: None,
    };
    let hits = tokio::task::spawn_blocking(move || {
        family_search::graph_search(&scope, &project, &args.query, limit)
    })
    .await
    .map_err(|_| graph_failure("join search worker"))?
    .map_err(|_| graph_failure("search graph symbols"))?;
    Ok(json!({"results": hits.into_iter().map(|hit| json!({
        "id": hit.id, "name": hit.name, "type": hit.kind, "kind": hit.kind,
        "file_path": hit.file_path, "line_start": hit.line_start, "signature": hit.signature,
    })).collect::<Vec<_>>() }))
}

pub(super) fn read_hub_identity(home: &Path) -> Result<(String, String), Response> {
    let machine =
        read_machine_id_from_home(home).map_err(|_| graph_failure("read hub machine identity"))?;
    let url = postgres_database_url_from_bootstrap_file(&home.join("bootstrap.yaml"))
        .map_err(|_| graph_failure("read hub bootstrap"))?
        .ok_or_else(|| graph_failure("resolve hub database"))?;
    Ok((machine, url))
}

pub(super) fn active_flag(values: &Map<String, Value>, key: &str) -> Result<bool, Response> {
    values.get(key).map_or(Ok(true), |value| {
        value
            .as_bool()
            .ok_or_else(|| graph_failure("decode published index setting"))
    })
}

struct SearchArgs {
    project_id: Option<String>,
    query: String,
    limit: Option<usize>,
}

impl SearchArgs {
    fn parse(raw: &str) -> Result<Self, Response> {
        let (mut project_id, mut query, mut raw_limit) = (None, None, None);
        for (key, value) in form_urlencoded::parse(raw.as_bytes()) {
            match key.as_ref() {
                "project_id" => project_id = Some(value.into_owned()),
                "q" => query = Some(value.into_owned()),
                "limit" => raw_limit = Some(value.into_owned()),
                _ => {}
            }
        }
        let mut errors = Vec::new();
        if query.is_none() {
            errors.push(json!({
                "type": "missing", "loc": ["query", "q"],
                "msg": "Field required", "input": null,
            }));
        }
        let limit = match raw_limit.as_deref() {
            None => Some(25),
            Some(value) => match integer_text(value) {
                Some(integer) => integer
                    .parse::<i64>()
                    .ok()
                    .and_then(|limit| usize::try_from(limit).ok()),
                None => {
                    errors.push(json!({
                        "type": "int_parsing", "loc": ["query", "limit"],
                        "msg": "Input should be a valid integer, unable to parse string as an integer",
                        "input": value,
                    }));
                    None
                }
            },
        };
        if !errors.is_empty() {
            return Err((
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"detail": errors})),
            )
                .into_response());
        }
        Ok(Self {
            project_id,
            query: query.unwrap_or_default(),
            limit,
        })
    }
}

// Pydantic accepts an optional sign, grouped digits and a zero decimal part for integers.
pub(super) fn integer_text(input: &str) -> Option<String> {
    let input = input.trim();
    let (integer, fraction) = input
        .split_once('.')
        .map_or((input, None), |(a, b)| (a, Some(b)));
    let digits = integer.strip_prefix(['+', '-']).unwrap_or(integer);
    let valid_digits = digits
        .split('_')
        .all(|group| !group.is_empty() && group.bytes().all(|byte| byte.is_ascii_digit()));
    let valid_fraction = fraction
        .is_none_or(|fraction| !fraction.is_empty() && fraction.bytes().all(|byte| byte == b'0'));
    (valid_digits && valid_fraction).then(|| integer.replace('_', ""))
}

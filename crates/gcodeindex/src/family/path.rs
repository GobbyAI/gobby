use std::collections::BTreeMap;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use gobby_code::node::hub::graph_views::{self, GraphPathResponse};
use gobby_core::family::FamilyContext;
use serde_json::{Value, json};

use super::graph::{falkor_config, graph_project, graph_state, validate_value};
use super::search::integer_text;
use super::{detail, graph_failure};

pub(super) async fn serve(context: &FamilyContext, query: Option<&str>) -> Response {
    match read(context, query.unwrap_or_default()).await {
        Ok(body) => Json(body).into_response(),
        Err(response) => *response,
    }
}

async fn read(context: &FamilyContext, query: &str) -> Result<GraphPathResponse, Box<Response>> {
    let fields: BTreeMap<_, _> = url::form_urlencoded::parse(query.as_bytes()).collect();
    let mut errors = Vec::new();
    let symbol_a = required(
        "symbol_a",
        fields.get("symbol_a").map(|value| value.as_ref()),
        &mut errors,
    );
    let symbol_b = required(
        "symbol_b",
        fields.get("symbol_b").map(|value| value.as_ref()),
        &mut errors,
    );
    let max_depth = max_depth(
        fields.get("max_depth").map(|value| value.as_ref()),
        &mut errors,
    );
    let (Some(symbol_a), Some(symbol_b)) = (symbol_a, symbol_b) else {
        return Err(query_errors(errors));
    };
    if !errors.is_empty() {
        return Err(query_errors(errors));
    }
    let (pool, active) = graph_state(context, "Code graph not available").await?;
    let project_id = fields.get("project_id").map(|value| value.as_ref());
    let (hub, scope) = graph_project(context, &pool, &active, project_id).await?;
    for (name, value) in [("symbol_a", symbol_a), ("symbol_b", symbol_b)] {
        if value.starts_with('-') {
            return Err(detail(
                StatusCode::BAD_REQUEST,
                &format!("Invalid {name}: value must not start with '-'"),
            ));
        }
    }
    validate_value("symbol_a", symbol_a)?;
    validate_value("symbol_b", symbol_b)?;
    let max_depth = max_depth.ok_or_else(|| graph_failure("graph path depth"))?;
    let falkor = falkor_config(context, pool, &active).await?;
    let (symbol_a, symbol_b) = (symbol_a.to_owned(), symbol_b.to_owned());
    tokio::task::spawn_blocking(move || {
        graph_views::path(&hub, &scope, falkor, &symbol_a, &symbol_b, max_depth)
            .map_err(|_| graph_failure("read graph path"))
    })
    .await
    .map_err(|_| graph_failure("join graph worker"))?
}

fn required<'a>(key: &str, value: Option<&'a str>, errors: &mut Vec<Value>) -> Option<&'a str> {
    if value.is_none() {
        errors.push(json!({
            "type": "missing", "loc": ["query", key], "msg": "Field required", "input": null,
        }));
    }
    value
}

fn max_depth(raw: Option<&str>, errors: &mut Vec<Value>) -> Option<usize> {
    let Some(raw) = raw else { return Some(6) };
    let Some(integer) = integer_text(raw) else {
        errors.push(json!({
            "type": "int_parsing", "loc": ["query", "max_depth"],
            "msg": "Input should be a valid integer, unable to parse string as an integer",
            "input": raw,
        }));
        return None;
    };
    if integer.starts_with('-')
        || integer
            .trim_start_matches('+')
            .bytes()
            .all(|byte| byte == b'0')
    {
        errors.push(json!({
            "type": "greater_than_equal", "loc": ["query", "max_depth"],
            "msg": "Input should be greater than or equal to 1",
            "input": raw, "ctx": {"ge": 1},
        }));
        return None;
    }
    integer.parse().ok()
}

fn query_errors(errors: Vec<Value>) -> Box<Response> {
    Box::new(
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": errors})),
        )
            .into_response(),
    )
}

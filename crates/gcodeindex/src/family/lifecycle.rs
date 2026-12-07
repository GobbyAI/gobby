use axum::Json;
use axum::http::{StatusCode, request::Parts};
use axum::response::{IntoResponse, Response};
use gobby_code::node::hub::family_lifecycle;
use gobby_core::admission;
use gobby_core::family::FamilyContext;
use serde_json::{Value, json};

use super::graph::{falkor_config, graph_project, graph_state};
use super::{grant_project, graph_failure};

pub(super) enum Action {
    Clear,
    Rebuild,
}

pub(super) async fn serve(context: &FamilyContext, parts: &Parts, action: Action) -> Response {
    match run(context, parts, action).await {
        Ok(body) if body.get("success").and_then(Value::as_bool) == Some(true) => {
            Json(body).into_response()
        }
        Ok(body) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"detail": body.get("error").cloned().unwrap_or_else(|| json!("Unknown error"))})),
        )
            .into_response(),
        Err(response) => *response,
    }
}

async fn run(
    context: &FamilyContext,
    parts: &Parts,
    action: Action,
) -> Result<Value, Box<Response>> {
    let (pool, active) = graph_state(context, "Code indexer not available").await?;
    let named = url::form_urlencoded::parse(parts.uri.query().unwrap_or_default().as_bytes())
        .filter(|(key, _)| key == "project_id")
        .map(|(_, value)| value.into_owned())
        .last();
    let project_id = grant_project(admission::of(parts), named)?;
    let (hub, scope) = graph_project(context, &pool, &active, project_id.as_deref()).await?;
    let falkor = falkor_config(context, pool, &active).await?;
    tokio::task::spawn_blocking(move || match action {
        Action::Clear => family_lifecycle::clear(&hub, &scope, falkor),
        Action::Rebuild => family_lifecycle::rebuild(&hub, &scope, falkor),
    })
    .await
    .map_err(|_| graph_failure("join graph lifecycle worker"))?
    .map_err(|_| graph_failure("run graph lifecycle operation"))
}

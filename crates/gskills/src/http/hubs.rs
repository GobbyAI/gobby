use std::collections::HashMap;
use std::sync::Arc;

use axum::Router;
use axum::extract::{Query, Request, State};
use axum::http::{Method, StatusCode};
use axum::response::Response;
use axum::routing::get;
use gobby_core::admission::{self, Admission, Caller, Refusal};
use serde_json::{Value, json};

use super::{Reply, detail, json_response, query_int, required_query};
use crate::hubs::HubReads;

const LIST: &str = "/api/skills/hubs";
const SEARCH: &str = "/api/skills/hubs/search";

pub(crate) fn claims(method: &Method, path: &str) -> bool {
    method == Method::GET && matches!(path, LIST | SEARCH)
}

pub(crate) fn router<S: Clone + Send + Sync + 'static>(hubs: Arc<HubReads>) -> Router<S> {
    Router::new()
        .route(LIST, get(serve))
        .route(SEARCH, get(serve))
        .with_state(hubs)
}

async fn serve(State(hubs): State<Arc<HubReads>>, request: Request) -> Response {
    let (parts, _) = request.into_parts();
    match admission::of(&parts) {
        Admission::Admitted(Caller::BrowserConfined(_)) => {
            return Refusal::new(StatusCode::FORBIDDEN, Some("browser_route_forbidden"))
                .into_response();
        }
        Admission::Admitted(_) => {}
        Admission::Rejected(refusal) => return refusal.clone().into_response(),
        Admission::Unauthenticated => {
            return Refusal::new(StatusCode::UNAUTHORIZED, Some("missing_auth")).into_response();
        }
    }
    let result = match parts.uri.path() {
        LIST => Ok(json!({"hubs": hubs.list(true)})),
        SEARCH => match Query::<HashMap<String, String>>::try_from_uri(&parts.uri) {
            Ok(Query(query)) => search(&hubs, &query).await,
            Err(_) => Err(detail(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Invalid query parameters",
            )),
        },
        _ => return Refusal::not_found().into_response(),
    };
    match result {
        Ok(value) => json_response(StatusCode::OK, value),
        Err((status, value)) => json_response(status, value),
    }
}

async fn search(hubs: &HubReads, query: &HashMap<String, String>) -> Reply<Value> {
    let text = required_query(query, "q")?;
    let limit = query_int(query, "limit", 20)?;
    let mut result = hubs
        .search(text, query.get("hub_name").cloned(), limit)
        .await;
    result["query"] = json!(text);
    Ok(result)
}

//! YAML export of the published desired overrides.

use std::sync::Arc;

use axum::body::Body;
use axum::extract::State;
use axum::http::{Response, StatusCode};
use gobby_core::config::{ValuePolicy, export_policy};
use gobby_core::route_family::ProxiedCheck;
use serde_json::{Value, json};

use crate::RuntimeState;
use crate::active_reads::{self, MASKED_SECRET, mask_reference_fields, unflatten};
use crate::config::{ActiveState, json_response};
use crate::json::Json;
use crate::pyyaml::safe_dump;

pub(crate) const TEMPLATE_PATH: &str = "/api/config/template";
pub(crate) const EXPORT_PATH: &str = "/api/config/export";

pub(crate) async fn export(State(state): State<Arc<RuntimeState>>) -> Response<Body> {
    match read(&state).await {
        Ok(active) => match export_content(&active) {
            Some(content) => json_response(
                StatusCode::OK,
                json!({"revision": active.revision, "content": content}),
            ),
            None => export_failed(),
        },
        Err(answer) => *answer,
    }
}

pub(crate) async fn check_export(
    state: &RuntimeState,
    status: StatusCode,
    response: &[u8],
) -> ProxiedCheck {
    if status != StatusCode::OK {
        return ProxiedCheck::Skipped;
    }
    let Ok(body) = serde_json::from_slice::<Value>(response) else {
        return ProxiedCheck::Mismatch("/".into());
    };
    let Some(revision) = body["revision"].as_i64() else {
        return ProxiedCheck::Mismatch("/revision".into());
    };
    let Ok(active) = read(state).await else {
        return ProxiedCheck::Skipped;
    };
    if active.revision != revision {
        return ProxiedCheck::Skipped;
    }
    match export_content(&active) {
        Some(content) if Some(content.as_str()) == body["content"].as_str() => {
            ProxiedCheck::Verified
        }
        _ => ProxiedCheck::Mismatch("/content".into()),
    }
}

async fn read(state: &RuntimeState) -> Result<ActiveState, Box<Response<Body>>> {
    active_reads::read(state, active_reads::runtime_not_ready, export_failed).await
}

fn export_content(active: &ActiveState) -> Option<String> {
    let flat = active
        .document
        .desired_overrides
        .iter()
        .filter_map(|(key, value)| Some((key.clone(), export_value(value, export_policy(key)?))))
        .collect();
    unflatten(flat).map(|tree| safe_dump(&tree))
}

fn export_value(value: &Value, policy: ValuePolicy) -> Json {
    let mut value = Json::from(value);
    match policy {
        ValuePolicy::Reference
            if !matches!(&value, Json::Null)
                && !matches!(&value, Json::Str(text) if text.is_empty()) =>
        {
            Json::Str(MASKED_SECRET.into())
        }
        ValuePolicy::MaskItems(fields) => {
            if let Json::Array(items) = &mut value {
                for item in items {
                    if let Json::Object(entries) = item {
                        mask_reference_fields(entries, &fields);
                    }
                }
            }
            value
        }
        _ => value,
    }
}

fn export_failed() -> Response<Body> {
    json_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        json!({
            "error": {
                "code": "persistence_indeterminate",
                "message": "Configuration export failed",
                "path": [],
                "retryable": false,
            },
        }),
    )
}

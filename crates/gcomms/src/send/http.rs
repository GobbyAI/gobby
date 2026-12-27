use std::sync::Arc;

use axum::extract::{FromRequest, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use gobby_core::domain_error::http::python;
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::{CommsSend, SendError, SendOutcome, SendRequest};
use crate::http::admit;
use crate::model::strip_sink_metadata;
use crate::outbound::agent_metadata;

#[derive(Deserialize)]
struct SendBody {
    channel_name: String,
    content: String,
    session_id: Option<String>,
    metadata: Option<Map<String, Value>>,
}

/// Construct the dormant send route without mounting it in the daemon.
pub fn http_router(send: Arc<dyn CommsSend>) -> Router {
    Router::new()
        .route("/api/comms/send", post(send_message))
        .with_state(send)
}

async fn send_message(State(send): State<Arc<dyn CommsSend>>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    if let Err(refusal) = admit(&parts) {
        return refusal.into_response();
    }
    let Json(body) =
        match Json::<SendBody>::from_request(Request::from_parts(parts, body), &()).await {
            Ok(body) => body,
            Err(error) => return detail(StatusCode::UNPROCESSABLE_ENTITY, &error.body_text()),
        };
    if let Some(metadata) = body.metadata.as_ref()
        && agent_metadata(metadata.clone(), false).len() != metadata.len()
    {
        return detail(
            StatusCode::BAD_REQUEST,
            "Metadata includes a reserved field",
        );
    }
    let request = SendRequest::Message {
        channel_name: body.channel_name,
        content: body.content,
        session_id: body.session_id,
        metadata: body.metadata,
        callback_project_id: None,
    };
    match send.send(&request).await {
        Ok(SendOutcome::Sent(mut row)) => {
            if let Some(Value::Object(metadata)) = row.get_mut("metadata_json") {
                strip_sink_metadata(metadata);
            }
            Json(row).into_response()
        }
        Ok(SendOutcome::NotFound(error)) => detail(StatusCode::NOT_FOUND, &error),
        Ok(SendOutcome::Invalid { error, .. }) => detail(StatusCode::BAD_REQUEST, &error),
        Ok(SendOutcome::Failed { error, .. }) => detail(
            StatusCode::BAD_GATEWAY,
            error
                .as_deref()
                .filter(|error| !error.is_empty())
                .unwrap_or("Message delivery failed"),
        ),
        Err(SendError::Unavailable) => detail(
            StatusCode::SERVICE_UNAVAILABLE,
            "Communications manager not available",
        ),
        Err(SendError::Unknown | SendError::Raised(_)) => {
            let (status, body) = python::internal_500(&DomainError::new(
                DomainErrorClass::Internal,
                "communications.send",
            ));
            (status, Json(body)).into_response()
        }
    }
}

fn detail(status: StatusCode, error: &str) -> Response {
    (status, Json(json!({"detail": error}))).into_response()
}

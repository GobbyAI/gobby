//! The native communications rows. Only the message list is routed; every other request
//! under the family's prefixes has no handler and is proxied to Python.

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::header::CONTENT_TYPE;
use axum::http::request::Parts;
use axum::http::{HeaderValue, Response, StatusCode};
use axum::routing::get;
use gobby_core::admission::{self, Admission, Caller, Refusal};
use gobby_core::domain_error::http::python;
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use serde_json::{Value, json};

use crate::family::CommsFamily;
use crate::model::CommsMessage;
use crate::query::read_query;
use crate::store::{self, StoreError};

pub(crate) const MESSAGES: &str = "/api/comms/messages";

pub(crate) fn router<S: Clone + Send + Sync + 'static>(family: CommsFamily) -> Router<S> {
    Router::new().route(
        MESSAGES,
        get(move |request: Request| {
            let family = family.clone();
            async move { list_messages(&family, request).await }
        }),
    )
}

/// `GET /api/comms/messages` (`src/gobby/servers/routes/communications.py:271-291`): the
/// messages the filters select, newest first, each in Python's `asdict` shape. FastAPI
/// validates the query before the handler runs, so a refused parameter answers 422 even
/// when the hub is out.
async fn list_messages(family: &CommsFamily, request: Request) -> Response<Body> {
    let (parts, _) = request.into_parts();
    if let Err(refusal) = admit(&parts) {
        return refusal.into_response();
    }
    let query = match read_query(parts.uri.query()) {
        Ok(query) => query,
        Err(errors) => {
            return json_response(StatusCode::UNPROCESSABLE_ENTITY, &json!({"detail": errors}));
        }
    };
    let Some(pool) = family.pool() else {
        return python_error(python::hub_unavailable());
    };
    match store::list_messages(pool, &query).await {
        Ok(messages) => json_response(
            StatusCode::OK,
            &Value::Array(messages.iter().map(python_row).collect()),
        ),
        Err(StoreError::Pool(_)) => python_error(python::hub_unavailable()),
        Err(_) => python_error(python::internal_500(&DomainError::new(
            DomainErrorClass::Internal,
            "communications.list_messages",
        ))),
    }
}

/// Admits the request's verified caller on the message list, or returns the answer that
/// refuses it. Python's agent capability matrix names only `GET /api/comms/channels` among
/// these rows (`src/gobby/servers/auth_service.py:154`), so an agent bearer, renewing or
/// not, is refused as off its matrix. No request to these rows produces a runtime grant, an
/// in-process call or daemon-owned work, and the family declares no browser scope, so the
/// front door has refused a confined caller before this runs.
pub(crate) fn admit(parts: &Parts) -> Result<&Caller, Refusal> {
    match admission::of(parts) {
        Admission::Rejected(refusal) => Err(refusal.clone()),
        Admission::Unauthenticated => {
            Err(Refusal::new(StatusCode::UNAUTHORIZED, Some("missing_auth")))
        }
        Admission::Admitted(
            caller @ (Caller::ApiKey { .. } | Caller::BreakGlass | Caller::Browser { .. }),
        ) => Ok(caller),
        Admission::Admitted(Caller::Agent(_)) => Err(Refusal::new(
            StatusCode::UNAUTHORIZED,
            Some("route_not_permitted"),
        )),
        Admission::Admitted(Caller::AgentRenewal(_)) => Err(Refusal::new(
            StatusCode::UNAUTHORIZED,
            Some("route_not_permitted"),
        )),
        Admission::Admitted(Caller::RuntimeGrant(_)) => {
            Err(Refusal::new(StatusCode::FORBIDDEN, None))
        }
        Admission::Admitted(
            Caller::BrowserConfined(_) | Caller::Internal { .. } | Caller::DaemonOwned { .. },
        ) => Err(Refusal::new(StatusCode::FORBIDDEN, None)),
    }
}

/// One message as FastAPI encodes Python's `asdict`: ids as strings and `created_at` as
/// `datetime.isoformat()`.
fn python_row(message: &CommsMessage) -> Value {
    json!({
        "id": message.id.to_string(),
        "channel_id": message.channel_id.to_string(),
        "direction": message.direction.as_str(),
        "content": message.content,
        "created_at": message.python_created_at(),
        "identity_id": message.identity_id.map(|id| id.to_string()),
        "content_type": message.content_type,
        "platform_message_id": message.platform_message_id,
        "platform_thread_id": message.platform_thread_id,
        "session_id": message.session_id.map(|id| id.to_string()),
        "status": message.status,
        "error": message.error,
        "metadata_json": crate::model::without_attachment_digest(&message.metadata_json),
    })
}

fn python_error((status, body): (StatusCode, Value)) -> Response<Body> {
    json_response(status, &body)
}

fn json_response(status: StatusCode, body: &Value) -> Response<Body> {
    let mut response = Response::new(Body::from(body.to_string()));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use uuid::Uuid;

    use super::*;
    use crate::inbound::files::ATTACHMENT_SHA256_KEY;
    use crate::model::Direction;

    #[test]
    fn message_projection_keeps_sink_owned_metadata_internal() {
        let row = CommsMessage {
            id: Uuid::nil(),
            channel_id: Uuid::nil(),
            direction: Direction::Inbound,
            content: "fixture".into(),
            created_at: Utc::now(),
            identity_id: None,
            content_type: "text".into(),
            platform_message_id: None,
            platform_thread_id: None,
            session_id: None,
            status: "received".into(),
            error: None,
            metadata_json: json!({
                "platform_channel_id": "room",
                (ATTACHMENT_SHA256_KEY): {"fixture": "private"},
                "operator_question": {"kind": "terminal"},
            }),
        };
        assert_eq!(
            python_row(&row)["metadata_json"],
            json!({"platform_channel_id": "room"})
        );
    }
}

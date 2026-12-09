//! GET and DELETE `/api/chat/{conversation_id}/messages`, as Python's chat router serves them.

use axum::body::Body;
use axum::extract::Request;
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderValue, Method, Response, StatusCode};
use gobby_core::domain_error::DomainError;
use gobby_core::domain_error::http::python::internal_500;
use percent_encoding::percent_decode_str;
use serde_json::{Value, json};

use crate::attachment_view;
use crate::family::{Access, ChatFamily};
use crate::query::{HistoryQuery, read_query};
use crate::store;

pub(crate) const HISTORY_ROUTE: &str = "/api/chat/{conversation_id}/messages";

/// A history request's decoded conversation ID, for the exact methods and path Python's
/// `/{conversation_id}/messages` routes serve. `/api/chat/attachments` is never one.
pub(crate) struct HistoryPath(String);

impl HistoryPath {
    pub(crate) fn of(method: &Method, path: &str) -> Option<Self> {
        if method != Method::GET && method != Method::DELETE {
            return None;
        }
        let segment = path.strip_prefix("/api/chat/")?.strip_suffix("/messages")?;
        if segment.is_empty() || segment.contains('/') || segment == "attachments" {
            return None;
        }
        // Starlette matches the decoded path, so a segment that decodes to a slash, or
        // does not decode as UTF-8, reaches no route there.
        let decoded = percent_decode_str(segment).decode_utf8().ok()?;
        if decoded.is_empty() || decoded.contains('/') || decoded == "attachments" {
            return None;
        }
        Some(Self(decoded.into_owned()))
    }
}

pub(crate) async fn serve(family: &ChatFamily, request: Request) -> Response<Body> {
    let (parts, _body) = request.into_parts();
    let path = HistoryPath::of(&parts.method, parts.uri.path());
    let (Some(services), Some(HistoryPath(conversation)), Access::Serve) =
        (family.services(), path, family.access(&parts))
    else {
        return json_response(StatusCode::NOT_FOUND, json!({"detail": "Not Found"}));
    };
    if parts.method == Method::GET {
        // FastAPI validates the query before the handler asks for the database.
        let HistoryQuery { after_seq, limit } = match read_query(parts.uri.query()) {
            Ok(query) => query,
            Err(detail) => {
                return json_response(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    json!({ "detail": detail }),
                );
            }
        };
        let Some(pool) = services.pool.as_deref() else {
            return unavailable();
        };
        let page = match store::history(pool, &conversation, after_seq, limit).await {
            Ok(mut page) => {
                match attachment_view::project(pool, &conversation, services.namespace, &mut page)
                    .await
                {
                    Ok(()) => page,
                    Err(error) => return internal(error),
                }
            }
            Err(error) => return internal(error),
        };
        match serde_json::to_value(&page) {
            Ok(body) => json_response(StatusCode::OK, body),
            Err(error) => internal(error),
        }
    } else {
        let Some(pool) = services.pool.as_deref() else {
            return unavailable();
        };
        match store::delete(pool, &conversation).await {
            Ok(deleted) => json_response(StatusCode::OK, json!({ "deleted": deleted })),
            Err(error) => internal(error),
        }
    }
}

fn unavailable() -> Response<Body> {
    json_response(
        StatusCode::SERVICE_UNAVAILABLE,
        json!({"detail": "Session manager not available"}),
    )
}

/// Python's global handler body. The cause is never rendered.
fn internal(error: impl std::error::Error + Send + Sync + 'static) -> Response<Body> {
    let (status, body) = internal_500(&DomainError::internal(error));
    json_response(status, body)
}

fn json_response(status: StatusCode, body: Value) -> Response<Body> {
    let mut response = Response::new(Body::from(body.to_string()));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
}

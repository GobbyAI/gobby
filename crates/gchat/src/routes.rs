//! GET and DELETE `/api/chat/{conversation_id}/messages`, as Python's chat router serves them.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderMap, HeaderValue, Method, Response, StatusCode, Uri};
use gobby_core::bootstrap::DatastoreMode;
use gobby_core::domain_error::DomainError;
use gobby_core::domain_error::http::python::internal_500;
use gobby_projects::files_owner::{FilesOwner, HistoryDeleteError, forward_history_delete};
use percent_encoding::percent_decode_str;
use serde_json::{Map, Value, json};

use crate::family::{Access, ChatFamily};
use crate::query::{HistoryQuery, read_query};
use crate::store;
use crate::{attachment_view, cleanup};

pub(crate) const HISTORY_ROUTE: &str = "/api/chat/{conversation_id}/messages";
const OWNER_RESPONSE_LIMIT: usize = 1024 * 1024;

/// A history request's decoded conversation ID, for the exact methods and path Python's
/// `/{conversation_id}/messages` routes serve. `/api/chat/attachments` is never one.
pub(crate) struct HistoryPath(pub(crate) String);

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
    } else if services.datastore == Some(DatastoreMode::Remote) {
        remote_delete(
            services.files_owner.as_deref(),
            &parts.uri,
            &parts.headers,
            &conversation,
        )
        .await
    } else {
        let Some(pool) = services.pool.as_ref() else {
            return unavailable();
        };
        let guard = services
            .history_delete_locks
            .lock(&conversation, parts.extensions.get())
            .await;
        // Keep the gate through both phases. If the request disconnects during cleanup,
        // the spawned task still holds it until cleanup completes.
        let cleanup = tokio::spawn({
            let pool = Arc::clone(pool);
            let files_home = services.files_home.clone();
            let namespace = services.namespace;
            let conversation = conversation.clone();
            async move {
                cleanup::conversation(&pool, files_home.as_deref(), namespace, &conversation)
                    .await
                    .map(|()| guard)
            }
        });
        let _guard = match cleanup.await {
            Ok(Ok(guard)) => guard,
            Ok(Err(error)) => return internal(error),
            Err(error) => return internal(error),
        };
        match store::delete(pool, &conversation).await {
            Ok(deleted) => json_response(StatusCode::OK, json!({ "deleted": deleted })),
            Err(error) => internal(error),
        }
    }
}

pub(crate) async fn remote_delete(
    owner: Option<&dyn FilesOwner>,
    uri: &Uri,
    headers: &HeaderMap,
    conversation: &str,
) -> Response<Body> {
    let Some(owner) = owner else {
        return owner_unavailable();
    };
    let query = form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes())
        .collect::<BTreeMap<_, _>>();
    let mut target = uri.path().to_owned();
    if !query.is_empty() {
        let query = form_urlencoded::Serializer::new(String::new())
            .extend_pairs(query)
            .finish();
        target.push('?');
        target.push_str(&query);
    }
    let Ok(target) = target.parse() else {
        return owner_unavailable();
    };
    let response = match forward_history_delete(owner, target, headers).await {
        Ok(response) => response,
        Err(HistoryDeleteError::Unavailable) => return owner_unavailable(),
        Err(HistoryDeleteError::RepeatedHop) => {
            return json_response(
                StatusCode::CONFLICT,
                json!({"detail": {"error": "hop_refused", "message": "repeated files proxy hop"}}),
            );
        }
        Err(HistoryDeleteError::InvalidTarget) => {
            return json_response(StatusCode::NOT_FOUND, json!({"detail": "Not Found"}));
        }
        Err(HistoryDeleteError::TimedOut) => {
            return owner_failure(format!(
                "Daemon request timed out: DELETE /api/chat/{conversation}/messages"
            ));
        }
        Err(HistoryDeleteError::Transport | HistoryDeleteError::ResponseTooLarge) => {
            return owner_failure("Files owner request failed");
        }
    };
    match response.status() {
        StatusCode::UNAUTHORIZED => json_response(
            StatusCode::UNAUTHORIZED,
            json!({"detail": "Daemon authentication failed: API key missing or stale; run 'gobby auth login' to provision this machine's bootstrap key"}),
        ),
        StatusCode::OK | StatusCode::PARTIAL_CONTENT | StatusCode::NOT_MODIFIED => {
            let is_json = response
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .is_some_and(|value| value.contains("application/json"));
            if !is_json {
                return owner_failure("hub returned a non-object JSON body");
            }

            let Ok(body) = to_bytes(response.into_body(), OWNER_RESPONSE_LIMIT).await else {
                return owner_failure("Files owner request failed");
            };
            match serde_json::from_slice::<Map<String, Value>>(&body) {
                Ok(object) => json_response(StatusCode::OK, Value::Object(object)),
                Err(_) => owner_failure("hub returned a non-object JSON body"),
            }
        }
        status => owner_failure(format!(
            "Daemon returned HTTP {} for the files owner request",
            status.as_u16()
        )),
    }
}

fn owner_unavailable() -> Response<Body> {
    json_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        json!({"detail": "Internal Server Error"}),
    )
}

fn owner_failure(detail: impl AsRef<str>) -> Response<Body> {
    json_response(StatusCode::BAD_GATEWAY, json!({"detail": detail.as_ref()}))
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

//! Request validation on the native Tasks routes outside the lifecycle POSTs: `GET /api/tasks`,
//! `POST /api/tasks`, `PATCH` and `DELETE /api/tasks/{id}`, the comment and dependency list and
//! add routes, and `POST /api/tasks/{id}/claim`. Where FastAPI answers 422, the native route
//! answers the same `{"detail": [...]}` body with the `Validation` class's 400
//! (`docs/contracts/domain-errors.md:121-124`) under the fixture waivers in
//! `tests/fixtures/tasks_validation_waivers.json`.
//!
//! Recorded cases are sent as recorded: each route validates its query or body before it reads
//! the database, so the recording's ids need no fixture rows. Cases marked source-derived have
//! no recording; they follow the Python route source.

use std::sync::Arc;

use anyhow::{Result, ensure};
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use gobby_core::admission::{Admission, Caller};
use gobby_core::domain_error::DomainError;
use gobby_core::family::{
    ConfigEpoch, ContextParts, DegradedServices, Extensions, FamilyContext, config_channel,
};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::{BoxFut, RouteFamily};
use gobby_tasks::closure::ClosureEvaluatorPort;
use gobby_tasks::family::TasksFamily;
use gobby_tasks::{AssignmentNotifier, AssignmentNotifierPort, CheckoutProbePort};
use serde_json::{Value, json};
use tower_service::Service;
use uuid::Uuid;

use super::http_lifecycle::waived;
use super::support::ROOT;
use super::{RecordingPublisher, with_relations};

macro_rules! recording {
    ($name:literal) => {
        serde_json::from_str::<Value>(include_str!(concat!(
            "../../../../tests/contracts/v3/",
            $name,
            ".json"
        )))?
    };
}

/// An assignment notifier that delivers nothing, so the family mounts its claim route.
struct Silent;

impl AssignmentNotifier for Silent {
    fn notify<'a>(
        &'a self,
        _task: &'a Value,
        _recipient: Uuid,
    ) -> BoxFut<'a, Result<(), DomainError>> {
        Box::pin(async { Ok(()) })
    }
}

/// The Tasks family router with an allowing closure evaluator and a silent notifier bound.
async fn validation_router(pool: Pool, url: String) -> Result<Router> {
    started_router(pool, url, Extensions::new()).await
}

/// The same router with `probe` reading the claimant's checkout.
pub(super) async fn router_with_probe(
    pool: Pool,
    url: String,
    probe: CheckoutProbePort,
) -> Result<Router> {
    let mut extensions = Extensions::new();
    extensions.insert(probe);
    started_router(pool, url, extensions).await
}

async fn started_router(pool: Pool, url: String, mut extensions: Extensions) -> Result<Router> {
    extensions.insert(ClosureEvaluatorPort(Arc::new(
        super::http_delete::Synthetic::allowing(),
    )));
    extensions.insert(AssignmentNotifierPort(Arc::new(Silent)));
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let context = FamilyContext::new(ContextParts {
        publisher: Arc::new(RecordingPublisher::new(url, "tasks")),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(Arc::new(pool)),
        config,
        home: Default::default(),
        degraded: DegradedServices::default(),
        config_publisher,
        startup: None,
        extensions,
    });
    let family = TasksFamily::new();
    RouteFamily::<()>::start(&family, &context)
        .await
        .map_err(|error| anyhow::anyhow!("starting Tasks test family: {error:?}"))?;
    Ok(family.router())
}

/// One admitted API-key request; `None` sends no body. A body that is not JSON is returned as
/// text.
pub(super) async fn send(
    router: &mut Router,
    method: Method,
    uri: &str,
    body: Option<&Value>,
) -> Result<(StatusCode, Value)> {
    match body {
        Some(body) => {
            let bytes = body.to_string().into_bytes();
            raw(router, method, uri, Some("application/json"), bytes).await
        }
        None => raw(router, method, uri, None, Vec::new()).await,
    }
}

/// One admitted API-key request of `bytes` as sent, with `content_type` if any.
async fn raw(
    router: &mut Router,
    method: Method,
    uri: &str,
    content_type: Option<&str>,
    bytes: Vec<u8>,
) -> Result<(StatusCode, Value)> {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .extension(Admission::Admitted(Caller::ApiKey {
            user_id: "validation-user".into(),
            machine_id: "validation-machine".into(),
            key_id: "validation-key".into(),
        }));
    if let Some(content_type) = content_type {
        request = request.header("content-type", content_type);
    }
    let request = request.body(Body::from(bytes))?;
    std::future::poll_fn(|cx| Service::<Request<Body>>::poll_ready(router, cx)).await?;
    let response = router.call(request).await?;
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await?;
    let body =
        serde_json::from_slice(&bytes).unwrap_or_else(|_| json!(String::from_utf8_lossy(&bytes)));
    Ok((status, body))
}

/// The recorded request's method, path with query, and body (`None` for a recorded null).
fn recorded_request(case: &Value) -> Result<(Method, String, Option<Value>)> {
    let request = &case["request"];
    let method = Method::from_bytes(request["method"].as_str().unwrap_or_default().as_bytes())?;
    let mut uri = request["path"].as_str().unwrap_or_default().to_owned();
    let query: Vec<String> = request["query"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(name, value)| format!("{name}={}", value.as_str().unwrap_or_default()))
        .collect();
    if !query.is_empty() {
        uri = format!("{uri}?{}", query.join("&"));
    }
    let body = Some(request["body"].clone()).filter(|body| !body.is_null());
    Ok((method, uri, body))
}

/// Each recorded 422 on these routes answers 400 with the recorded body. Every case runs and
/// each mismatch is reported.
#[test]
fn recorded_validation_refusals_answer_400() -> Result<()> {
    let cases = || -> Result<Vec<Value>> {
        Ok(vec![
            recording!("tasks_http_list_limit_zero"),
            recording!("tasks_http_create_bad_type"),
            recording!("tasks_http_create_missing_title"),
            recording!("tasks_http_create_null_priority"),
            recording!("tasks_http_create_null_task_type"),
            recording!("tasks_http_update_null_affected_files"),
            recording!("tasks_http_comments_list_limit_501"),
            recording!("tasks_http_dependencies_list_bad_direction"),
            recording!("tasks_http_dependency_add_bad_dep_type"),
        ])
    };
    let cases = cases()?;
    with_relations(async move |_client, pool, url| {
        let mut router = validation_router(pool, url).await?;
        let mut failures = Vec::new();
        for case in &cases {
            let (method, uri, body) = recorded_request(case)?;
            let (status, answer) = send(&mut router, method, &uri, body.as_ref()).await?;
            if (status.as_u16(), answer.clone()) != waived(case)? {
                failures.push(format!("{} answered {status} {answer}", case["name"]));
            }
        }
        ensure!(failures.is_empty(), "{}", failures.join("\n"));
        Ok(())
    })
}

/// Source-derived: `cascade: bool = Query(False)` on DELETE
/// (src/gobby/servers/routes/tasks.py:397), and the required request models of POST comments
/// (tasks_comment_routes.py:74-75) and POST claim (tasks_lifecycle_routes.py:110-111) sent
/// without a body. Every case runs and each mismatch is reported.
#[test]
fn source_derived_validation_refusals_answer_400() -> Result<()> {
    with_relations(async |_client, pool, url| {
        let mut router = validation_router(pool, url).await?;
        let missing = json!({"detail": [
            {"type": "missing", "loc": ["body"], "msg": "Field required", "input": null}
        ]});
        let expected = [
            (
                Method::DELETE,
                format!("/api/tasks/{ROOT}?cascade=maybe"),
                json!({"detail": [{
                    "type": "bool_parsing", "loc": ["query", "cascade"],
                    "msg": "Input should be a valid boolean, unable to interpret input",
                    "input": "maybe",
                }]}),
            ),
            (
                Method::POST,
                format!("/api/tasks/{ROOT}/comments"),
                missing.clone(),
            ),
            (Method::POST, format!("/api/tasks/{ROOT}/claim"), missing),
        ];
        let mut failures = Vec::new();
        for (method, uri, body) in expected {
            let label = format!("{method} {uri}");
            let (status, answer) = send(&mut router, method, &uri, None).await?;
            if (status, &answer) != (StatusCode::BAD_REQUEST, &body) {
                failures.push(format!("{label} answered {status} {answer}"));
            }
        }
        ensure!(failures.is_empty(), "{}", failures.join("\n"));
        Ok(())
    })
}

/// Source-derived from FastAPI's body read (`fastapi/routing.py` `get_request_handler`), as
/// the lifecycle routes already read it (`http_lifecycle::bodies_are_read_as_fastapi_reads_them`):
/// `json.loads`' error position and message, with a JSON Content-Type or none; the raw text
/// when the media type is not JSON, which no model accepts; a JSON `null` as a missing body;
/// and its 400 for bytes that are not UTF-8, UTF-16 or UTF-32 text. Each body route
/// reads its body before its database, so no case needs a fixture row. Every case runs and each
/// mismatch is reported.
#[test]
fn bodies_are_read_as_fastapi_reads_them() -> Result<()> {
    with_relations(async |_client, pool, url| {
        let mut router = validation_router(pool, url).await?;
        let routes = [
            (Method::POST, "/api/tasks".to_owned()),
            (Method::PATCH, format!("/api/tasks/{ROOT}")),
            (Method::POST, format!("/api/tasks/{ROOT}/dependencies")),
            (Method::POST, format!("/api/tasks/{ROOT}/comments")),
            (Method::POST, format!("/api/tasks/{ROOT}/claim")),
        ];
        let decode = |at: usize, error: &str| {
            json!({"detail": [{
                "type": "json_invalid", "loc": ["body", at], "msg": "JSON decode error",
                "input": {}, "ctx": {"error": error},
            }]})
        };
        let json = Some("application/json");
        let cases: [(Option<&str>, &[u8], Value); 6] = [
            (
                json,
                b"{bad",
                decode(1, "Expecting property name enclosed in double quotes"),
            ),
            (json, br#"{"reason": "a"} x"#, decode(16, "Extra data")),
            (
                None,
                b"{bad",
                decode(1, "Expecting property name enclosed in double quotes"),
            ),
            (
                Some("text/plain"),
                b"{}",
                json!({"detail": [{
                    "type": "model_attributes_type", "loc": ["body"],
                    "msg": "Input should be a valid dictionary or object to extract fields from",
                    "input": "{}",
                }]}),
            ),
            (
                json,
                b"null",
                json!({"detail": [
                    {"type": "missing", "loc": ["body"], "msg": "Field required", "input": null}
                ]}),
            ),
            (
                json,
                b"{\"title\":\"\xff\"}",
                json!({"detail": "There was an error parsing the body"}),
            ),
        ];
        let mut failures = Vec::new();
        for (method, uri) in &routes {
            for (content_type, bytes, expected) in &cases {
                let label = format!(
                    "{method} {uri} {content_type:?} {}",
                    String::from_utf8_lossy(bytes)
                );
                let (status, answer) = raw(
                    &mut router,
                    method.clone(),
                    uri,
                    *content_type,
                    bytes.to_vec(),
                )
                .await?;
                if (status, &answer) != (StatusCode::BAD_REQUEST, expected) {
                    failures.push(format!("{label} answered {status} {answer}"));
                }
            }
        }
        // `TaskClaimRequest` (tasks_lifecycle_routes.py:24-28) reports every field error in
        // declaration order: the missing `session_id`, then the unreadable `force`.
        let uri = format!("/api/tasks/{ROOT}/claim");
        let (status, answer) = raw(
            &mut router,
            Method::POST,
            &uri,
            json,
            br#"{"force":"maybe"}"#.to_vec(),
        )
        .await?;
        let expected = json!({"detail": [
            {
                "type": "missing", "loc": ["body", "session_id"], "msg": "Field required",
                "input": {"force": "maybe"},
            },
            {
                "type": "bool_parsing", "loc": ["body", "force"],
                "msg": "Input should be a valid boolean, unable to interpret input",
                "input": "maybe",
            },
        ]});
        if (status, &answer) != (StatusCode::BAD_REQUEST, &expected) {
            failures.push(format!("POST {uri} force only answered {status} {answer}"));
        }
        ensure!(failures.is_empty(), "{}", failures.join("\n"));
        Ok(())
    })
}

/// The fixture copy of the 400-for-422 waivers (D48, D84): one entry per Tasks route whose
/// native validation answers 400, in the committed manifest's five-field shape, and none
/// committed yet. The Tasks family still defaults to the proxy; the activation commit that
/// flips these surfaces moves every entry into docs/contracts/parity-waivers.json, and this
/// test then fails and tells it to delete the fixture copy.
#[test]
fn validation_waivers_stay_a_fixture_copy() -> Result<()> {
    let fixture: Value =
        serde_json::from_str(include_str!("../fixtures/tasks_validation_waivers.json"))?;
    let committed: Value = serde_json::from_str(include_str!(
        "../../../../docs/contracts/parity-waivers.json"
    ))?;
    ensure!(fixture["schema_version"] == committed["schema_version"]);
    let entries = fixture["waivers"].as_array().cloned().unwrap_or_default();
    let mut surfaces = Vec::new();
    for entry in &entries {
        let fields = entry.as_object().map(|object| {
            let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
            keys.sort_unstable();
            keys
        });
        ensure!(
            fields
                == Some(vec![
                    "behaviour",
                    "decision",
                    "id",
                    "replacement",
                    "surface"
                ])
                && entry.as_object().is_some_and(|object| object
                    .values()
                    .all(|value| { value.as_str().is_some_and(|text| !text.is_empty()) })),
            "malformed waiver {entry}"
        );
        let id = entry["id"].as_str().unwrap_or_default();
        ensure!(
            committed["waivers"]
                .as_array()
                .is_some_and(|waivers| waivers.iter().all(|waiver| waiver["id"] != id)),
            "{id} is in the committed manifest; delete the fixture copy"
        );
        surfaces.push(entry["surface"].as_str().unwrap_or_default());
    }
    ensure!(
        surfaces
            == [
                "HTTP POST /api/tasks/{task_id}/escalate",
                "HTTP POST /api/tasks/{task_id}/de-escalate",
                "HTTP POST /api/tasks/{task_id}/reopen",
                "HTTP POST /api/tasks/{task_id}/close",
                "HTTP GET /api/tasks",
                "HTTP POST /api/tasks",
                "HTTP PATCH /api/tasks/{task_id}",
                "HTTP DELETE /api/tasks/{task_id}",
                "HTTP GET /api/tasks/{task_id}/comments",
                "HTTP POST /api/tasks/{task_id}/comments",
                "HTTP GET /api/tasks/{task_id}/dependencies",
                "HTTP POST /api/tasks/{task_id}/dependencies",
                "HTTP POST /api/tasks/{task_id}/claim",
            ],
        "waived surfaces {surfaces:?}"
    );
    Ok(())
}

//! The agent-definition write routes: create (`agents.py:281-348`), delete (`:442-456`),
//! restore (`:458-470`) and import of a bundled template (`:836-880`), over the rows
//! [`crate::definition_store`] writes.
//!
//! The gate has already admitted the operator, so a body is read only now (approved ruling
//! 2, widened in coordinator message `57cb245d`). [`definition_request`] reads and checks
//! create's. Import reads the embedded template the file stem names (T9), keyed apart from
//! the name the template declares. Each route keeps Python's status codes, its defects
//! included: a restore whose name a live row holds answers 500, as does an id that is not a
//! UUID.

use axum::body::Body;
use axum::http::{HeaderMap, Response, StatusCode};
use serde_json::{Value, json};

use crate::agent_model::{AgentDefinitionBody, InputMode, ValidationIssue};
use crate::definition_reads::{AGENT_TEMPLATES, Services, internal, json_answer, parameters};
use crate::definition_request;
use crate::definition_store::{self, NewRow, StoredRow, WriteFailed};
// The tag that marks a row bundled sync owns; create drops it (`agents.py:333-338`).
use crate::sync::BUNDLED_TAG;
use crate::yaml;

/// The list fields create passes as `value or []`.
const EMPTY_WHEN_NULL: &[&str] = &[
    "fallbacks",
    "blocked_tools",
    "blocked_mcp_tools",
    "implementation_domains",
    "task_categories",
];

/// `POST /definitions`: validate the request, build the body as Python's handler does, and
/// write it create-only.
pub(crate) async fn create(services: &Services, headers: &HeaderMap, body: Body) -> Response<Body> {
    let mut fields = match definition_request::read(headers, body).await {
        Ok(fields) => fields,
        Err(refusal) => return *refusal,
    };
    let project_id = fields
        .shift_remove("project_id")
        .and_then(|project_id| project_id.as_str().map(str::to_owned));
    let tags = fields.shift_remove("tags").and_then(|tags| {
        tags.as_array().map(|tags| {
            tags.iter()
                .filter_map(Value::as_str)
                .filter(|tag| *tag != BUNDLED_TAG)
                .map(str::to_owned)
                .collect()
        })
    });
    if fields.get("workflows").is_none_or(Value::is_null) {
        fields.insert(
            "workflows".to_owned(),
            json!({"rule_selectors": {"include": ["tag:default"]}}),
        );
    }
    for field in EMPTY_WHEN_NULL {
        if fields.get(*field).is_some_and(Value::is_null) {
            fields.insert((*field).to_owned(), json!([]));
        }
    }
    let body = match AgentDefinitionBody::validate(Value::Object(fields), InputMode::IgnoreExtras) {
        Ok(body) => body,
        Err(issues) => return detail(StatusCode::BAD_REQUEST, &validation_text(&issues)),
    };
    let row = new_row(&body, project_id, tags);
    created(definition_store::create_only(&services.pool, row).await)
}

/// `DELETE /definitions/{definition_id}`.
pub(crate) async fn delete(services: &Services, id: &str) -> Response<Body> {
    match definition_store::delete(&services.pool, id).await {
        Ok(true) => json_answer(
            StatusCode::OK,
            &json!({"status": "success", "deleted": true}),
        ),
        Ok(false) => detail(StatusCode::NOT_FOUND, "Definition not found"),
        Err(_) => internal(),
    }
}

/// `POST /definitions/{definition_id}/restore`: a missing row and a widened `network` answer
/// 404; a name conflict falls to the catch-all 500, as in Python.
pub(crate) async fn restore(services: &Services, id: &str) -> Response<Body> {
    match definition_store::restore(&services.pool, id).await {
        Ok(row) => success(&row),
        Err(WriteFailed::NotFound(text) | WriteFailed::Invalid(text)) => {
            detail(StatusCode::NOT_FOUND, &text)
        }
        Err(_) => internal(),
    }
}

/// `POST /definitions/import/{name}`: copy the bundled template the file stem `name` names
/// into a row under the name it declares.
pub(crate) async fn import(services: &Services, name: &str, query: Option<&str>) -> Response<Body> {
    let project_id = parameters(query).remove("project_id");
    if !safe_name(name) {
        return detail(StatusCode::BAD_REQUEST, "Invalid agent definition name");
    }
    let Some(asset) = services
        .assets
        .get(&format!("{AGENT_TEMPLATES}/{name}.yaml"))
    else {
        return detail(
            StatusCode::NOT_FOUND,
            &format!("File-based agent definition '{name}' not found"),
        );
    };
    let text = match std::str::from_utf8(asset) {
        Ok(text) => text,
        Err(error) => return detail(StatusCode::BAD_REQUEST, &error.to_string()),
    };
    // A YAML error, and a document that is not a mapping, fall to Python's catch-all.
    let Ok(Value::Object(mut data)) = yaml::decode(text) else {
        return internal();
    };
    data.entry("name")
        .or_insert_with(|| Value::String(name.to_owned()));
    let body = match AgentDefinitionBody::validate(Value::Object(data), InputMode::IgnoreExtras) {
        Ok(body) => body,
        Err(issues) => return detail(StatusCode::BAD_REQUEST, &validation_text(&issues)),
    };
    let row = new_row(&body, project_id, None);
    created(definition_store::create_only(&services.pool, row).await)
}

/// The row a validated body writes, with the columns Python takes from it.
fn new_row(
    body: &AgentDefinitionBody,
    project_id: Option<String>,
    tags: Option<Vec<String>>,
) -> NewRow {
    let normalized = body.normalized();
    let text = |field: &str| normalized[field].as_str().map(str::to_owned);
    NewRow {
        name: text("name").unwrap_or_default(),
        project_id,
        description: text("description"),
        enabled: normalized["enabled"].as_bool().unwrap_or(true),
        tags,
        dumped: normalized.as_object().cloned().unwrap_or_default(),
    }
}

/// The answer to a create or an import: a name conflict is 409 and a `ValueError` 400.
fn created(result: Result<StoredRow, WriteFailed>) -> Response<Body> {
    match result {
        Ok(row) => success(&row),
        Err(WriteFailed::Conflict(text)) => detail(StatusCode::CONFLICT, &text),
        Err(WriteFailed::Invalid(text)) => detail(StatusCode::BAD_REQUEST, &text),
        Err(_) => internal(),
    }
}

/// `{"status": "success", "definition": row.to_dict()}`.
fn success(row: &StoredRow) -> Response<Body> {
    match row.to_dict() {
        Ok(definition) => json_answer(
            StatusCode::OK,
            &json!({"status": "success", "definition": definition}),
        ),
        Err(_) => internal(),
    }
}

/// `_SAFE_DEFINITION_NAME` (`agents.py:58-60`): `^[A-Za-z0-9][A-Za-z0-9_-]{0,127}$`.
fn safe_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    bytes.len() <= 128
        && bytes.first().is_some_and(u8::is_ascii_alphanumeric)
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(*byte, b'_' | b'-'))
}

/// The body's validation errors as one text, in pydantic's leading form.
fn validation_text(issues: &[ValidationIssue]) -> String {
    let count = issues.len();
    let plural = if count == 1 { "" } else { "s" };
    let mut text = format!("{count} validation error{plural} for AgentDefinitionBody");
    for issue in issues {
        text.push('\n');
        text.push_str(&issue.location.join("."));
        text.push_str("\n  ");
        text.push_str(&issue.message);
    }
    text
}

fn detail(status: StatusCode, detail: &str) -> Response<Body> {
    json_answer(status, &json!({"detail": detail}))
}

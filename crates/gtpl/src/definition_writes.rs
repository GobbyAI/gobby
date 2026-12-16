//! The agent-definition write routes: create (`agents.py:281-348`), update (`:350-440`),
//! delete (`:442-456`), restore (`:458-470`), the three PATCH routes (`:476-615`) and import
//! of a bundled template (`:836-880`), over the rows [`crate::definition_store`] writes.
//!
//! The gate has already admitted the operator, so a body is read only now (approved ruling
//! 2, widened in coordinator message `57cb245d`). [`definition_request`] reads and checks
//! each one. Import reads the embedded template the file stem names (T9), keyed apart from
//! the name the template declares. Each route keeps Python's status codes, its defects
//! included: a restore or an update whose name a live row holds answers 500, as does a delete
//! or restore id that is not a UUID.

use axum::body::Body;
use axum::http::{HeaderMap, Response, StatusCode};
use gobby_core::postgres_pool::Pool;
use serde_json::{Map, Value, json};

use crate::agent_model::python::lax_float;
use crate::agent_model::{AgentDefinitionBody, InputMode, ValidationIssue, normalized_workflows};
use crate::definition_reads::{AGENT_TEMPLATES, Services, internal, json_answer, parameters};
use crate::definition_request::{self, CREATE, RULE_SELECTORS, RULES, UPDATE, VARIABLES};
use crate::definition_store::{self, Edit, NewRow, StoredRow, WriteFailed};
// The tag that marks a row bundled sync owns; create drops it (`agents.py:333-338`).
use crate::sync::BUNDLED_TAG;
use crate::sync::rule_store::RegexExtractor;
use crate::yaml;

/// The model a definition body validates as, as pydantic's errors name it.
pub(crate) const BODY: &str = "AgentDefinitionBody";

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
    let mut fields = match definition_request::read(&CREATE, headers, body).await {
        Ok(fields) => fields,
        Err(refusal) => return *refusal,
    };
    let project_id = fields
        .shift_remove("project_id")
        .and_then(|project_id| project_id.as_str().map(str::to_owned));
    let tags = fields.shift_remove("tags").and_then(|tags| own_tags(&tags));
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
        Err(issues) => return detail(StatusCode::BAD_REQUEST, &validation_text(BODY, &issues)),
    };
    let row = new_row(&body, project_id, tags);
    created(definition_store::create_only(&services.pool, row, services.extract).await)
}

/// `PUT /definitions/{definition_id}`: the sent fields replace the stored body's, and the
/// merged body is stored as sent once it validates.
pub(crate) async fn update(
    services: &Services,
    headers: &HeaderMap,
    id: &str,
    body: Body,
) -> Response<Body> {
    let mut fields = match definition_request::read(&UPDATE, headers, body).await {
        Ok(fields) => fields,
        Err(refusal) => return *refusal,
    };
    if fields.is_empty() {
        return detail(StatusCode::BAD_REQUEST, "No fields to update");
    }
    if let Some(timeout) = fields.get_mut("timeout")
        && let Ok(number) = lax_float(timeout)
    {
        *timeout = number;
    }
    let enabled = fields.shift_remove("enabled").map(|sent| sent.as_bool());
    let tags = fields.shift_remove("tags").map(|sent| own_tags(&sent));
    let text = |field: &str| {
        fields
            .get(field)
            .map(|sent| sent.as_str().map(str::to_owned))
    };
    let (name, description) = (text("name").flatten(), text("description"));
    let step_workflow = fields.get("step_workflow").cloned();
    let change = move |row: &StoredRow| {
        let mut body = row.body.clone();
        body.extend(fields);
        AgentDefinitionBody::validate_stored(&mut body)
            .map_err(|issues| WriteFailed::Invalid(validation_text(BODY, &issues)))?;
        // An update can neither add nor remove the sync-ownership tag.
        let synced = row
            .tags
            .iter()
            .flatten()
            .any(|tag| tag.as_str() == BUNDLED_TAG);
        let tags = tags.map(|mut tags| {
            if synced {
                tags.get_or_insert_default()
                    .insert(0, BUNDLED_TAG.to_owned());
            }
            tags
        });
        let edit = Edit {
            body: Some(body),
            description,
            enabled,
            tags,
            step_workflow,
        };
        Ok((edit, ()))
    };
    let result = definition_store::edit(
        &services.pool,
        id,
        name.as_deref(),
        services.extract,
        change,
    )
    .await;
    match result {
        Ok((row, ())) => success(&row),
        Err(WriteFailed::NotFound(text)) => detail(StatusCode::NOT_FOUND, &text),
        Err(WriteFailed::Invalid(text) | WriteFailed::Mistyped(text)) => {
            detail(StatusCode::BAD_REQUEST, &text)
        }
        Err(_) => internal(),
    }
}

/// `PATCH /definitions/{definition_id}/rules`.
pub(crate) async fn patch_rules(
    services: &Services,
    headers: &HeaderMap,
    id: &str,
    body: Body,
) -> Response<Body> {
    let sent = match definition_request::read(&RULES, headers, body).await {
        Ok(sent) => sent,
        Err(refusal) => return *refusal,
    };
    patched(services, id, "rules", move |body| {
        edit_rules(body, items(&sent, "add"), items(&sent, "remove"))
    })
    .await
}

/// Drops `remove` from the body's rules, then appends each of `add` the list lacks. Returns the
/// new list.
pub(crate) fn edit_rules(
    body: &mut Map<String, Value>,
    add: &[Value],
    remove: &[Value],
) -> Result<Value, WriteFailed> {
    let workflows = stored_workflows(body)?;
    let mut rules = match workflows.get("rules") {
        None => Vec::new(),
        Some(Value::Array(rules)) => rules.clone(),
        Some(other) => return Err(not_iterable(other)),
    };
    edit_list(&mut rules, remove, add);
    let rules = Value::Array(rules);
    workflows.insert("rules".to_owned(), rules.clone());
    Ok(rules)
}

/// `PATCH /definitions/{definition_id}/rule-selectors`: the stored `workflows` validate first
/// and are written back with their defaults.
pub(crate) async fn patch_rule_selectors(
    services: &Services,
    headers: &HeaderMap,
    id: &str,
    body: Body,
) -> Response<Body> {
    let sent = match definition_request::read(&RULE_SELECTORS, headers, body).await {
        Ok(sent) => sent,
        Err(refusal) => return *refusal,
    };
    patched(services, id, "rule_selectors", move |body| {
        let stored = body.get("workflows").cloned().unwrap_or_default();
        let mut workflows = normalized_workflows(stored)
            .map_err(|issues| WriteFailed::Invalid(validation_text("AgentWorkflows", &issues)))?;
        let list = |part: &str| {
            let stored = workflows["rule_selectors"][part].as_array();
            stored.cloned().unwrap_or_default()
        };
        let (mut include, mut exclude) = (list("include"), list("exclude"));
        let sent = |field: &str| items(&sent, field);
        edit_list(&mut include, sent("remove_include"), sent("add_include"));
        edit_list(&mut exclude, sent("remove_exclude"), sent("add_exclude"));
        let selectors = json!({"include": include, "exclude": exclude});
        workflows["rule_selectors"] = selectors.clone();
        body.insert("workflows".to_owned(), workflows);
        Ok(selectors)
    })
    .await
}

/// `PATCH /definitions/{definition_id}/variables`.
pub(crate) async fn patch_variables(
    services: &Services,
    headers: &HeaderMap,
    id: &str,
    body: Body,
) -> Response<Body> {
    let mut sent = match definition_request::read(&VARIABLES, headers, body).await {
        Ok(sent) => sent,
        Err(refusal) => return *refusal,
    };
    let set = match sent.shift_remove("set") {
        Some(Value::Object(set)) => set,
        _ => Map::new(),
    };
    patched(services, id, "variables", move |body| {
        edit_variables(body, set, items(&sent, "remove"))
    })
    .await
}

/// Drops the variables `remove` names from the body, then sets those of `set`. Returns the new
/// map.
pub(crate) fn edit_variables(
    body: &mut Map<String, Value>,
    set: Map<String, Value>,
    remove: &[Value],
) -> Result<Value, WriteFailed> {
    let workflows = stored_workflows(body)?;
    let mut variables = match workflows.get("variables") {
        None => Map::new(),
        Some(Value::Object(variables)) => variables.clone(),
        Some(other) => return Err(not_iterable(other)),
    };
    for name in remove.iter().filter_map(Value::as_str) {
        variables.shift_remove(name);
    }
    variables.extend(set);
    let variables = Value::Object(variables);
    workflows.insert("variables".to_owned(), variables.clone());
    Ok(variables)
}

/// Runs a PATCH route's `change` on the stored body, unknown keys and the step workflow
/// included, and answers what it returns under `key`. Every `ValueError` answers 404, the
/// refusals of the write included (`agents.py:525-531`).
async fn patched(
    services: &Services,
    id: &str,
    key: &str,
    change: impl FnOnce(&mut Map<String, Value>) -> Result<Value, WriteFailed> + Send,
) -> Response<Body> {
    match edit_body(&services.pool, id, services.extract, change).await {
        Ok((_, answer)) => json_answer(StatusCode::OK, &json!({"status": "success", key: answer})),
        Err(WriteFailed::NotFound(text) | WriteFailed::Invalid(text)) => {
            detail(StatusCode::NOT_FOUND, &text)
        }
        Err(WriteFailed::Mistyped(text)) => detail(StatusCode::BAD_REQUEST, &text),
        Err(_) => internal(),
    }
}

/// Edits a live row's body under the definition's mutation lock. Returns the written row and what
/// `change` returned.
pub(crate) async fn edit_body(
    pool: &Pool,
    id: &str,
    extract: RegexExtractor,
    change: impl FnOnce(&mut Map<String, Value>) -> Result<Value, WriteFailed> + Send,
) -> Result<(StoredRow, Value), WriteFailed> {
    definition_store::edit(pool, id, None, extract, move |row| {
        let mut body = row.body.clone();
        let answer = change(&mut body)?;
        let edit = Edit {
            body: Some(body),
            ..Edit::default()
        };
        Ok((edit, answer))
    })
    .await
}

/// The body's `workflows`, added empty when it has none. Python fails on any other type with
/// an `AttributeError`, its catch-all 500.
fn stored_workflows(body: &mut Map<String, Value>) -> Result<&mut Map<String, Value>, WriteFailed> {
    body.entry("workflows")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or(WriteFailed::Failed)
}

/// Python's `TypeError` for a null list or mapping. Any other mistyped value fails closed.
fn not_iterable(value: &Value) -> WriteFailed {
    if value.is_null() {
        WriteFailed::Mistyped("'NoneType' object is not iterable".to_owned())
    } else {
        WriteFailed::Failed
    }
}

/// Takes the items `remove` lists out of `list`, then adds each one `add` lists that it lacks.
fn edit_list(list: &mut Vec<Value>, remove: &[Value], add: &[Value]) {
    list.retain(|item| !remove.contains(item));
    for item in add {
        if !list.contains(item) {
            list.push(item.clone());
        }
    }
}

/// A sent list; empty when it was not sent or is null.
fn items<'a>(sent: &'a Map<String, Value>, field: &str) -> &'a [Value] {
    sent.get(field)
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

/// The tags a request sent, without the one that marks a row bundled sync owns; `None` for
/// null.
fn own_tags(sent: &Value) -> Option<Vec<String>> {
    let tags = sent.as_array()?.iter().filter_map(Value::as_str);
    Some(
        tags.filter(|tag| *tag != BUNDLED_TAG)
            .map(str::to_owned)
            .collect(),
    )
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
        Err(issues) => return detail(StatusCode::BAD_REQUEST, &validation_text(BODY, &issues)),
    };
    let row = new_row(&body, project_id, None);
    created(definition_store::create_only(&services.pool, row, services.extract).await)
}

/// The row a validated body writes, with the columns Python takes from it.
pub(crate) fn new_row(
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

/// The validation errors of `model` as one text, in pydantic's leading form.
pub(crate) fn validation_text(model: &str, issues: &[ValidationIssue]) -> String {
    let count = issues.len();
    let plural = if count == 1 { "" } else { "s" };
    let mut text = format!("{count} validation error{plural} for {model}");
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

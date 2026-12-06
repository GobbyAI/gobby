//! The task writes over HTTP: `POST /api/tasks`, `DELETE /api/tasks/{id}` and the
//! dependency edge routes (`servers/routes/tasks.py:305-332,394-417`,
//! `tasks_dependency_routes.py:23-29,160-186`).
//!
//! Python's routes call storage directly, with no session protection policy. The
//! vacated parent a delete reports goes to closure only once B0-CLOSE binds the
//! walk, and `task_created`/`task_deleted` frames wait on the plan's change events,
//! so the family stays proxied until both land.

use axum::body::{Body, Bytes};
use axum::extract::{Path, State};
use axum::http::request::Parts;
use axum::http::{Response, StatusCode};
use gobby_core::admission::{json_text, py_strip};
use gobby_core::session_ref::py_isdigit;
use serde_json::{Map, Value, json};
use tokio_postgres::Client;
use uuid::Uuid;

use super::{
    Failure, Reads, admitted_task, answer, confined, connect, id, internal, project, reply,
};
use crate::detail::{resolve_mcp_task_reference, scoped_reference};
use crate::query::hydrate;
use crate::write::WriteError;
use crate::write::create::{NewTask, create_task};
use crate::write::crud::{DeleteMode, delete_task};
use crate::write::dependencies::{DependencyType, add_dependency, remove_dependency};

/// The `detail` of a route's own `except Exception` (`tasks.py:330-332,415-417`).
fn route_internal(error: impl std::fmt::Display) -> Failure {
    tracing::error!(target: "gobby.tasks", "a native task write failed: {error}");
    Failure::value_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Internal server error".into(),
    )
}

pub(super) async fn create(State(pool): State<Reads>, parts: Parts, body: Bytes) -> Response<Body> {
    let write = async {
        let mut body = JsonBody::of(&body)?;
        let title = body.string("title", false);
        let description = body.string("description", true);
        let priority = body.int("priority");
        let task_type = body.task_type();
        let parent_task_id = body.string("parent_task_id", true);
        let labels = body.strings("labels");
        let category = body.string("category", true);
        let validation_criteria = body.string("validation_criteria", true);
        let implementation_domain = body.domain();
        let project_id = body.string("project_id", true);
        body.finish()?;

        let confined = confined(&parts)?;
        let client = connect(&pool).await?;
        let project_id = project(&client, &parts, confined, project_id.flatten())
            .await?
            .map_err(|message| Failure::value_error(StatusCode::BAD_REQUEST, message))?;
        let category = category.flatten();
        let implementation_domain = implementation_domain.flatten();
        if category.as_deref() == Some("code") && implementation_domain.is_none() {
            return Err(Failure::value_error(
                StatusCode::BAD_REQUEST,
                "Code tasks require implementation_domain.".into(),
            ));
        }
        let store = pool.as_ref().ok_or(Failure::Unavailable)?;
        // Storage checks out its own connection: hold none across it.
        drop(client);
        let task = NewTask {
            project_id,
            title: title.flatten().unwrap_or_default(),
            description: description.flatten(),
            parent_task_id: parent_task_id.flatten(),
            priority: priority.unwrap_or(2),
            task_type: task_type.unwrap_or_else(|| "task".into()),
            labels: labels.flatten(),
            category,
            validation_criteria: validation_criteria.flatten(),
            implementation_domain,
        };
        let created = create_task(store, &task)
            .await
            .map_err(|error| match error {
                WriteError::Invalid(message) => {
                    Failure::value_error(StatusCode::BAD_REQUEST, message)
                }
                closed @ WriteError::ParentClosed { .. } => {
                    Failure::value_error(StatusCode::BAD_REQUEST, closed.to_string())
                }
                other => route_internal(other),
            })?;
        let created = Uuid::parse_str(&created).map_err(route_internal)?;
        let client = connect(&pool).await?;
        let reader: &Client = &client;
        hydrate(reader, &[created])
            .await
            .map_err(route_internal)?
            .pop()
            .map(|(full, _)| full)
            .ok_or_else(|| route_internal("the created task did not read back"))
    };
    match write.await {
        Ok(task) => reply(StatusCode::CREATED, &task),
        Err(failure) => failure.into_response(),
    }
}

pub(super) async fn delete(
    State(pool): State<Reads>,
    Path(reference): Path<String>,
    parts: Parts,
) -> Response<Body> {
    let write = async {
        let cascade = cascade(&parts)?;
        let client = connect(&pool).await?;
        let task = admitted_task(&client, &parts, &reference, StatusCode::NOT_FOUND).await?;
        let pool = pool.as_ref().ok_or(Failure::Unavailable)?;
        drop(client);
        let mode = DeleteMode {
            cascade,
            unlink: false,
        };
        let deleted = delete_task(pool, id(&task), mode)
            .await
            .map_err(|error| match error {
                WriteError::HasChildren(message) | WriteError::HasDependents(message) => {
                    Failure::value_error(StatusCode::CONFLICT, message)
                }
                WriteError::NotFound(_) | WriteError::Invalid(_) => {
                    Failure::value_error(StatusCode::NOT_FOUND, error.to_string())
                }
                other => route_internal(other),
            })?;
        if !deleted.found {
            return Err(Failure::value_error(
                StatusCode::NOT_FOUND,
                "Task not found".into(),
            ));
        }
        Ok(json!({"deleted": true, "id": id(&task)}))
    };
    answer(write.await)
}

/// `cascade: bool = Query(False)`, parsed as pydantic parses a query boolean.
fn cascade(parts: &Parts) -> Result<bool, Failure> {
    let mut query = super::Query::of(parts);
    let cascade = query.bool("cascade").unwrap_or(false);
    query.finish()?;
    Ok(cascade)
}

pub(super) async fn add_edge(
    State(pool): State<Reads>,
    Path(reference): Path<String>,
    parts: Parts,
    body: Bytes,
) -> Response<Body> {
    let write = async {
        let mut body = JsonBody::of(&body)?;
        let depends_on = body.string("depends_on", false);
        let dep_type = body.dep_type();
        body.finish()?;
        let client = connect(&pool).await?;
        let task = admitted_task(&client, &parts, &reference, StatusCode::BAD_REQUEST).await?;
        let blocker = resolve_in(
            &client,
            &depends_on.flatten().unwrap_or_default(),
            &task["project_id"],
        )
        .await?
        .map_err(|message| Failure::value_error(StatusCode::BAD_REQUEST, message))?;
        let pool = pool.as_ref().ok_or(Failure::Unavailable)?;
        drop(client);
        let dep_type = dep_type.unwrap_or(DependencyType::Blocks);
        let edge = add_dependency(pool, id(&task), &blocker, dep_type)
            .await
            .map_err(|error| match error {
                WriteError::Cycle { .. } => {
                    Failure::value_error(StatusCode::CONFLICT, error.to_string())
                }
                WriteError::SelfDependency | WriteError::NotFound(_) | WriteError::Invalid(_) => {
                    Failure::value_error(StatusCode::BAD_REQUEST, error.to_string())
                }
                other => internal(other),
            })?;
        Ok::<_, Failure>(json!({
            "id": edge.id,
            "task_id": edge.task_id,
            "depends_on": edge.depends_on,
            "dep_type": edge.dep_type.as_str(),
            "created_at": edge.created_at,
        }))
    };
    match write.await {
        Ok(edge) => reply(StatusCode::CREATED, &edge),
        Err(failure) => failure.into_response(),
    }
}

pub(super) async fn remove_edge(
    State(pool): State<Reads>,
    Path((reference, blocker)): Path<(String, String)>,
    parts: Parts,
) -> Response<Body> {
    let write = async {
        let client = connect(&pool).await?;
        let task = admitted_task(&client, &parts, &reference, StatusCode::NOT_FOUND).await?;
        let blocker = resolve_in(&client, &blocker, &task["project_id"])
            .await?
            .map_err(|message| Failure::value_error(StatusCode::NOT_FOUND, message))?;
        let pool = pool.as_ref().ok_or(Failure::Unavailable)?;
        drop(client);
        let removed = remove_dependency(pool, id(&task), &blocker, DependencyType::Blocks)
            .await
            .map_err(|error| match error {
                WriteError::NotFound(_) | WriteError::Invalid(_) => {
                    Failure::value_error(StatusCode::NOT_FOUND, error.to_string())
                }
                other => internal(other),
            })?;
        if !removed {
            return Err(Failure::value_error(
                StatusCode::NOT_FOUND,
                "Dependency not found".into(),
            ));
        }
        Ok(json!({"removed": true, "task_id": id(&task), "depends_on": blocker}))
    };
    answer(write.await)
}

/// `resolve_task(ref, project_id=task.project_id)`: a numbered reference names a
/// task of the dependent's project.
async fn resolve_in(
    client: &Client,
    reference: &str,
    project: &Value,
) -> Result<Result<String, String>, Failure> {
    let reference = py_strip(reference);
    if reference.is_empty() {
        return Ok(Err("task_id must be non-empty".to_owned()));
    }
    let resolved = if reference.starts_with('#') || py_isdigit(reference) {
        scoped_reference(client, reference, project.as_str().unwrap_or_default()).await
    } else {
        resolve_mcp_task_reference(client, reference, None).await
    };
    resolved.map_err(internal)
}

/// A JSON request body read as FastAPI binds a pydantic model, collecting every
/// field error before answering 422.
struct JsonBody {
    fields: Map<String, Value>,
    errors: Vec<Value>,
}

impl JsonBody {
    fn of(bytes: &[u8]) -> Result<Self, Failure> {
        let unprocessable = |error: Value| {
            Failure::Detail(StatusCode::UNPROCESSABLE_ENTITY, Value::Array(vec![error]))
        };
        if bytes.is_empty() {
            return Err(unprocessable(json!({
                "type": "missing", "loc": ["body"], "msg": "Field required", "input": null,
            })));
        }
        let parsed = json_text(bytes).and_then(|text| serde_json::from_str::<Value>(&text).ok());
        match parsed {
            Some(Value::Object(fields)) => Ok(Self {
                fields,
                errors: Vec::new(),
            }),
            Some(other) => Err(unprocessable(json!({
                "type": "model_attributes_type",
                "loc": ["body"],
                "msg": "Input should be a valid dictionary or object to extract fields from",
                "input": other,
            }))),
            None => Err(unprocessable(json!({
                "type": "json_invalid",
                "loc": ["body", 0],
                "msg": "JSON decode error",
                "input": {},
                "ctx": {"error": "Expecting value"},
            }))),
        }
    }

    fn refuse(&mut self, kind: &str, loc: Value, msg: &str, input: &Value, ctx: Option<Value>) {
        let mut error = json!({"type": kind, "loc": loc, "msg": msg, "input": input});
        if let Some(ctx) = ctx {
            error["ctx"] = ctx;
        }
        self.errors.push(error);
    }

    /// A `str` field; `optional` admits null. `None` is absent or refused,
    /// `Some(None)` an explicit null.
    fn string(&mut self, name: &str, optional: bool) -> Option<Option<String>> {
        match self.fields.get(name).cloned() {
            None if optional => None,
            None => {
                let input = Value::Object(self.fields.clone());
                self.refuse(
                    "missing",
                    json!(["body", name]),
                    "Field required",
                    &input,
                    None,
                );
                None
            }
            Some(Value::Null) if optional => Some(None),
            Some(Value::String(text)) => Some(Some(text)),
            Some(other) => {
                self.refuse(
                    "string_type",
                    json!(["body", name]),
                    "Input should be a valid string",
                    &other,
                    None,
                );
                None
            }
        }
    }

    /// `priority: int = 2` in lax JSON mode: integers, integral floats and
    /// integer strings.
    fn int(&mut self, name: &str) -> Option<i64> {
        let value = self.fields.get(name)?.clone();
        let loc = json!(["body", name]);
        let parsed = match &value {
            Value::Number(number) => match number.as_i64() {
                Some(int) => Ok(int),
                None => match number.as_f64() {
                    Some(float) if float.fract() == 0.0 => Ok(float as i64),
                    _ => Err((
                        "int_from_float",
                        "Input should be a valid integer, got a number with a fractional part",
                    )),
                },
            },
            Value::String(text) => py_strip(text).parse::<i64>().map_err(|_| {
                (
                    "int_parsing",
                    "Input should be a valid integer, unable to parse string as an integer",
                )
            }),
            _ => Err(("int_type", "Input should be a valid integer")),
        };
        match parsed {
            // A value past the column's range fails at INSERT, as Python's does.
            Ok(int) => Some(int),
            Err((kind, msg)) => {
                self.refuse(kind, loc, msg, &value, None);
                None
            }
        }
    }

    /// `labels: list[str] | None`.
    fn strings(&mut self, name: &str) -> Option<Option<Vec<String>>> {
        match self.fields.get(name)?.clone() {
            Value::Null => Some(None),
            Value::Array(items) => {
                let before = self.errors.len();
                let mut strings = Vec::with_capacity(items.len());
                for (index, item) in items.iter().enumerate() {
                    match item {
                        Value::String(text) => strings.push(text.clone()),
                        other => self.refuse(
                            "string_type",
                            json!(["body", name, index]),
                            "Input should be a valid string",
                            other,
                            None,
                        ),
                    }
                }
                (self.errors.len() == before).then_some(Some(strings))
            }
            other => {
                self.refuse(
                    "list_type",
                    json!(["body", name]),
                    "Input should be a valid list",
                    &other,
                    None,
                );
                None
            }
        }
    }

    /// `task_type: str = "task"` with its `validate_task_type` field validator.
    fn task_type(&mut self) -> Option<String> {
        // Absent takes the default; a present null is refused as a non-string.
        if !self.fields.contains_key("task_type") {
            return None;
        }
        let raw = self.string("task_type", false).flatten()?;
        match crate::write::create::validate_task_type(&raw) {
            Ok(normalized) => Some(normalized),
            Err(error) => {
                self.refuse(
                    "value_error",
                    json!(["body", "task_type"]),
                    &format!("Value error, {error}"),
                    &Value::String(raw),
                    Some(json!({"error": {}})),
                );
                None
            }
        }
    }

    /// `implementation_domain: Literal["backend", "frontend", "fullstack"] | None`.
    fn domain(&mut self) -> Option<Option<String>> {
        const EXPECTED: &str = "'backend', 'frontend' or 'fullstack'";
        match self.fields.get("implementation_domain")?.clone() {
            Value::Null => Some(None),
            Value::String(text)
                if ["backend", "frontend", "fullstack"].contains(&text.as_str()) =>
            {
                Some(Some(text))
            }
            other => {
                self.refuse(
                    "literal_error",
                    json!(["body", "implementation_domain"]),
                    &format!("Input should be {EXPECTED}"),
                    &other,
                    Some(json!({"expected": EXPECTED})),
                );
                None
            }
        }
    }

    /// `dep_type: Literal["blocks", "related", "discovered-from"] = "blocks"`.
    fn dep_type(&mut self) -> Option<DependencyType> {
        const EXPECTED: &str = "'blocks', 'related' or 'discovered-from'";
        let value = self.fields.get("dep_type")?.clone();
        match value.as_str() {
            Some("blocks") => Some(DependencyType::Blocks),
            Some("related") => Some(DependencyType::Related),
            Some("discovered-from") => Some(DependencyType::DiscoveredFrom),
            _ => {
                self.refuse(
                    "literal_error",
                    json!(["body", "dep_type"]),
                    &format!("Input should be {EXPECTED}"),
                    &value,
                    Some(json!({"expected": EXPECTED})),
                );
                None
            }
        }
    }

    fn finish(self) -> Result<(), Failure> {
        if self.errors.is_empty() {
            return Ok(());
        }
        Err(Failure::Detail(
            StatusCode::UNPROCESSABLE_ENTITY,
            Value::Array(self.errors),
        ))
    }
}

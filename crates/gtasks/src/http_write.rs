//! The task writes over HTTP: `POST /api/tasks`, `PATCH` and `DELETE /api/tasks/{id}`, the
//! dependency edge routes and comment create and delete
//! (`servers/routes/tasks.py:305-332,345-392,394-417`, `tasks_dependency_routes.py:23-29,160-186`,
//! `tasks_comment_routes.py:74-185`).
//!
//! Python's routes call storage directly, with no session protection policy. A committed
//! create, update or delete publishes its `task_created`, `task_updated` or `task_deleted`
//! frame. An update or delete closes the parent it vacated through the family's bound closure
//! evaluator.

use std::sync::Arc;
use std::time::SystemTime;

use axum::body::{Body, Bytes};
use axum::extract::{Path, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, Response, StatusCode};
use gobby_core::admission::{self, Admission, Caller, py_strip};
use gobby_core::family::FramePublisher;
use gobby_core::machine::read_machine_id_from_home;
use gobby_core::postgres_pool::Pool;
use gobby_core::session_ref::py_isdigit;
use serde_json::{Map, Value, json};
use tokio_postgres::Client;
use uuid::Uuid;

use super::{
    Failure, Handles, Reads, admitted_task, answer, body, confined, connect, id, internal, project,
    reply, zulu_times,
};
use crate::close::VacatedClose;
use crate::close::envelope::archive_closed_plans;
use crate::detail::scoped_reference;
use crate::model::isoformat;
use crate::query::hydrate;
use crate::write::WriteError;
use crate::write::comments::{
    CommentDeletion, NewComment, create_comment as insert_comment, delete_comment as remove_comment,
};
use crate::write::create::{NewTask, create_task};
use crate::write::crud::{DeleteMode, WriteWithCloseError, delete_task_closing};
use crate::write::dependencies::{DependencyType, add_dependency, remove_dependency};
use crate::write::labels::LabelActor;
use crate::write::update::{TaskPatch, UpdateCheck, update_checked_with_close, validated};

/// The `detail` of a route's own `except Exception` (`tasks.py:330-332,415-417`).
fn route_internal(error: impl std::fmt::Display) -> Failure {
    tracing::error!(target: "gobby.tasks", "a native task write failed: {error}");
    Failure::value_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Internal server error".into(),
    )
}

/// `POST /api/tasks` (`tasks.py:305-332`). The task is committed before its
/// `task_created` frame is published.
pub(super) async fn create(
    State(handles): State<Handles>,
    parts: Parts,
    body: Bytes,
) -> Response<Body> {
    let pool = &handles.pool;
    let write = async {
        let mut body = JsonBody::of(&parts.headers, &body)?;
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
        let client = connect(pool).await?;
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
        let client = connect(pool).await?;
        let reader: &Client = &client;
        let mut task = hydrate(reader, &[created])
            .await
            .map_err(route_internal)?
            .pop()
            .map(|(full, _)| full)
            .ok_or_else(|| route_internal("the created task did not read back"))?;
        // `_apply_owner_ref` mutates the broadcast dict in place, so the body carries it too.
        super::add_owner_refs(reader, std::slice::from_mut(&mut task)).await;
        if let Some(publisher) = &handles.publisher {
            publish_task_event(
                publisher.as_ref(),
                "task_created",
                &task["id"],
                task.clone(),
            );
        }
        Ok(task)
    };
    match write.await {
        Ok(task) => reply(StatusCode::CREATED, &task),
        Err(failure) => failure.into_response(),
    }
}

/// `DELETE /api/tasks/{id}` (`tasks.py:395-419`). The deletion is committed before its
/// `task_deleted` frame is published, and the parent it vacated then goes through the
/// bound closure evaluator. A denied or unevaluated parent stays open and the delete
/// answers as usual. A failure after the commit keeps the delete, answers the route's
/// 500 and publishes nothing. With no bound evaluator the route refuses before any read
/// or write.
pub(super) async fn delete(
    State(handles): State<Handles>,
    Path(reference): Path<String>,
    parts: Parts,
) -> Response<Body> {
    let pool = &handles.pool;
    let write = async {
        let evaluator = handles.closure.as_deref().ok_or(Failure::Unavailable)?;
        let cascade = cascade(&parts)?;
        let client = connect(pool).await?;
        let task = admitted_task(&client, &parts, &reference, StatusCode::NOT_FOUND).await?;
        let store = pool.as_ref().ok_or(Failure::Unavailable)?;
        drop(client);
        let mode = DeleteMode {
            cascade,
            unlink: false,
        };
        let (deleted, vacated) = delete_task_closing(store, id(&task), mode, evaluator)
            .await
            .map_err(|error| match error {
                WriteWithCloseError::Write(
                    WriteError::HasChildren(message) | WriteError::HasDependents(message),
                ) => Failure::value_error(StatusCode::CONFLICT, message),
                WriteWithCloseError::Write(
                    error @ (WriteError::NotFound(_) | WriteError::Invalid(_)),
                ) => Failure::value_error(StatusCode::NOT_FOUND, error.to_string()),
                other => route_internal(other),
            })?;
        archive_vacated(&handles, store, vacated).await;
        if !deleted.found {
            return Err(Failure::value_error(
                StatusCode::NOT_FOUND,
                "Task not found".into(),
            ));
        }
        if let Some(publisher) = &handles.publisher {
            let payload = json!({"id": id(&task), "owner_session_ref": null});
            publish_task_event(publisher.as_ref(), "task_deleted", &task["id"], payload);
        }
        Ok(json!({"deleted": true, "id": id(&task)}))
    };
    answer(write.await)
}

/// Archive the plans of the ancestors a delete or move closed, as Python does after its commit
/// (`_close.py:223`), with the machine id the close route reads.
async fn archive_vacated(handles: &Handles, store: &Arc<Pool>, vacated: Option<VacatedClose>) {
    let Some(vacated) = vacated else {
        return;
    };
    match handles.home.as_deref().map(read_machine_id_from_home) {
        Some(Ok(machine)) => {
            archive_closed_plans(Arc::clone(store), vacated.closed, vacated.stamp, machine).await;
        }
        _ => tracing::warn!(
            target: "gobby.tasks",
            "no machine id; the plans of closed ancestors were not archived"
        ),
    }
}

/// `TaskUpdateRequest`'s declared fields (`tasks.py:86-115`); any other is an extra.
const UPDATE_FIELDS: [&str; 10] = [
    "title",
    "description",
    "priority",
    "task_type",
    "labels",
    "parent_task_id",
    "category",
    "validation_criteria",
    "implementation_domain",
    "affected_files",
];

/// `PATCH /api/tasks/{id}` (`tasks.py:345-392`). The body binds first (400), then the task
/// resolves (404), then extras are refused (400). A body that sets no field answers the task
/// unchanged and publishes nothing. Labels replace the task's, null clearing them, under
/// storage's security-review removal rule only, judged inside the update's transaction before
/// any field is written; a refusal is the route's 400 and publishes nothing. The update is
/// committed before its `task_updated` frame is published; a failure after the commit keeps
/// the update, answers the route's 500 and publishes nothing. With no bound evaluator the
/// route refuses before any read or write, as delete does.
pub(super) async fn update(
    State(handles): State<Handles>,
    Path(reference): Path<String>,
    parts: Parts,
    body: Bytes,
) -> Response<Body> {
    let pool = &handles.pool;
    let write = async {
        let evaluator = handles.closure.as_deref().ok_or(Failure::Unavailable)?;
        let mut body = JsonBody::of(&parts.headers, &body)?;
        let extras = body.extras(&UPDATE_FIELDS);
        let set = UPDATE_FIELDS
            .iter()
            .any(|field| body.fields.contains_key(*field));
        let title = body.string("title", true);
        let description = body.string("description", true);
        let priority = body.nullable_int("priority");
        let task_type = body.nullable_task_type();
        // A null list stores none (`_updates.py:150-151`).
        let labels = body.strings("labels").map(Option::unwrap_or_default);
        let parent_task_id = body.string("parent_task_id", true);
        let category = body.string("category", true);
        let validation_criteria = body.string("validation_criteria", true);
        let implementation_domain = body.domain();
        let affected_files = body.list("affected_files");
        body.finish()?;

        let client = connect(pool).await?;
        let mut task = admitted_task(&client, &parts, &reference, StatusCode::NOT_FOUND).await?;
        if !extras.is_empty() {
            return Err(Failure::value_error(
                StatusCode::BAD_REQUEST,
                format!("Unsupported task field(s): {}.", extras.join(", ")),
            ));
        }
        if !set {
            super::add_owner_refs(&client, std::slice::from_mut(&mut task)).await;
            return Ok(task);
        }
        let null_title = matches!(title, Some(None));
        let patch = TaskPatch {
            title: title.flatten(),
            description,
            parent_task_id,
            priority,
            validation_criteria,
            category,
            task_type,
            implementation_domain,
            affected_files,
            labels,
            ..TaskPatch::default()
        };
        // A null title fails storage's NOT NULL after its field checks, which Python answers
        // with the route's 500. Its parent checks, which need the transaction, are not run here.
        if null_title {
            return Err(match validated(&patch) {
                Err(error) => Failure::value_error(StatusCode::BAD_REQUEST, error.to_string()),
                Ok(_) => route_internal("a null task title"),
            });
        }
        // A confined caller reaches a new parent only in its own project (ruling 50).
        let check = UpdateCheck {
            confined_project: confined(&parts)?.map(str::to_owned),
            label_actor: Some(label_actor(&parts)),
            ..UpdateCheck::default()
        };
        let store = pool.as_ref().ok_or(Failure::Unavailable)?;
        drop(client);
        let (_, vacated) = update_checked_with_close(store, id(&task), &patch, &check, evaluator)
            .await
            .map_err(|error| match error {
                WriteWithCloseError::Write(WriteError::Invalid(message)) => {
                    Failure::value_error(StatusCode::BAD_REQUEST, message)
                }
                // The route's `except ValueError` (`tasks.py:383-385`); nothing was written.
                WriteWithCloseError::Write(refused @ WriteError::Label(_)) => {
                    Failure::value_error(StatusCode::BAD_REQUEST, refused.to_string())
                }
                WriteWithCloseError::Write(missing @ WriteError::NotFound(_)) => {
                    Failure::value_error(StatusCode::NOT_FOUND, missing.to_string())
                }
                other => route_internal(other),
            })?;
        archive_vacated(&handles, store, vacated).await;
        let updated = Uuid::parse_str(id(&task)).map_err(route_internal)?;
        let client = connect(pool).await?;
        let reader: &Client = &client;
        let mut task = hydrate(reader, &[updated])
            .await
            .map_err(route_internal)?
            .pop()
            .map(|(full, _)| full)
            .ok_or_else(|| route_internal("the updated task did not read back"))?;
        super::add_owner_refs(reader, std::slice::from_mut(&mut task)).await;
        if let Some(publisher) = &handles.publisher {
            publish_task_event(
                publisher.as_ref(),
                "task_updated",
                &task["id"],
                task.clone(),
            );
        }
        Ok(task)
    };
    answer(write.await)
}

/// Who storage's security-review removal rule judges for PATCH. Python's route runs storage
/// under `operator_label_changes` when the request has no principal, which every caller
/// admitted to the route is (`tasks.py:373-381`). A managed agent's bearer is no route of the
/// family's capability matrix, so it never reaches PATCH; if it did, it would be judged as a
/// call with no session and refused.
fn label_actor(parts: &Parts) -> LabelActor {
    match admission::of(parts) {
        Admission::Admitted(
            Caller::Agent(_) | Caller::AgentRenewal(_) | Caller::RuntimeGrant(_),
        ) => LabelActor::Session(None),
        _ => LabelActor::Operator,
    }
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
        let mut body = JsonBody::of(&parts.headers, &body)?;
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
        let mut row = json!({
            "id": edge.id,
            "task_id": edge.task_id,
            "depends_on": edge.depends_on,
            "dep_type": edge.dep_type.as_str(),
            "created_at": edge.created_at,
        });
        zulu_times(&mut row);
        Ok::<_, Failure>(row)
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

/// `POST /api/tasks/{id}/comments` (`tasks_comment_routes.py:74-138`). The comment is
/// committed before its `task_comment_added` frame is published.
pub(super) async fn create_comment(
    State(handles): State<Handles>,
    Path(reference): Path<String>,
    parts: Parts,
    body: Bytes,
) -> Response<Body> {
    let write = async {
        let mut body = JsonBody::of(&parts.headers, &body)?;
        let text = body.string("body", false);
        let author = body.string("author", false);
        // A `str` with a default: absent is "session", null is refused.
        let author_type = if body.fields.contains_key("author_type") {
            body.string("author_type", false)
        } else {
            Some(Some("session".to_owned()))
        };
        let parent_comment_id = body.string("parent_comment_id", true);
        body.finish()?;
        let text = text.flatten().unwrap_or_default();
        let author = author.flatten().unwrap_or_default();
        let author_type = author_type.flatten().unwrap_or_default();
        if let Some(detail) = create_refusal(&author_type, &author) {
            return Err(Failure::value_error(StatusCode::FORBIDDEN, detail.into()));
        }

        let client = connect(&handles.pool).await?;
        let task = admitted_task(&client, &parts, &reference, StatusCode::BAD_REQUEST).await?;
        let pool = handles.pool.as_ref().ok_or(Failure::Unavailable)?;
        drop(client);
        let parent_comment_id = parent_comment_id.flatten();
        let comment = NewComment {
            task_id: id(&task),
            parent_comment_id: parent_comment_id.as_deref(),
            author: &author,
            author_type: &author_type,
            body: &text,
        };
        let mut row = insert_comment(pool, &comment)
            .await
            .map_err(|error| match error {
                WriteError::Invalid(message) => {
                    Failure::value_error(StatusCode::BAD_REQUEST, message)
                }
                other => route_internal(other),
            })?;
        // The frame keeps `isoformat()` timestamps (`json_dumps`); only the HTTP body is
        // FastAPI-encoded with `Z`.
        if let Some(publisher) = &handles.publisher {
            publish_comment_added(publisher.as_ref(), &task, &row);
        }
        zulu_times(&mut row);
        Ok(row)
    };
    answer(write.await)
}

/// The route's 403 for an author type only the daemon records.
fn create_refusal(author_type: &str, author: &str) -> Option<&'static str> {
    match author_type {
        "task_claim_flow" => Some("Claim flow records are daemon-owned"),
        "close_receipt" => {
            Some("Close receipts cannot be created here; only land_commit records them")
        }
        "task_attestation" => {
            Some("Task attestations are recorded only through record_attestation")
        }
        "task_step" => Some("Retired task evidence cannot be created through comments"),
        "system" if author.starts_with("migration:") => {
            Some("Migration snapshots are recorded only by schema migrations")
        }
        _ => None,
    }
}

/// `broadcast_task("task_comment_added", {**row, "task_ref": ...})`.
fn publish_comment_added(publisher: &dyn FramePublisher, task: &Value, row: &Value) {
    let task_ref = match task["seq_num"].as_i64() {
        Some(seq) if seq != 0 => format!("#{seq}"),
        _ => id(task).chars().take(8).collect(),
    };
    let mut payload = row.clone();
    payload["task_ref"] = json!(task_ref);
    payload["owner_session_ref"] = Value::Null;
    publish_task_event(publisher, "task_comment_added", &row["id"], payload);
}

/// The `task_event` frame of `broadcast_task` (`websocket/broadcast.py:570-583`). Python's
/// broadcast is best-effort, so a refused publication leaves the committed write as it is.
fn publish_task_event(publisher: &dyn FramePublisher, event: &str, task_id: &Value, task: Value) {
    let message = json!({
        "type": "task_event",
        "event": event,
        "task_id": task_id,
        "timestamp": isoformat(SystemTime::now().into()),
        "task": task,
    });
    let _refused = publisher.publish_frames(&message, vec![message.to_string()]);
}

/// `DELETE /api/tasks/{id}/comments/{comment_id}` (`tasks_comment_routes.py:140-185`).
pub(super) async fn delete_comment(
    State(pool): State<Reads>,
    Path((reference, comment_id)): Path<(String, String)>,
    parts: Parts,
) -> Response<Body> {
    let write = async {
        let client = connect(&pool).await?;
        let task = admitted_task(&client, &parts, &reference, StatusCode::BAD_REQUEST).await?;
        let store = pool.as_ref().ok_or(Failure::Unavailable)?;
        drop(client);
        match remove_comment(store, id(&task), &comment_id)
            .await
            .map_err(route_internal)?
        {
            CommentDeletion::Deleted => Ok(json!({"deleted": true})),
            CommentDeletion::Protected(detail) => {
                Err(Failure::value_error(StatusCode::FORBIDDEN, detail.into()))
            }
            CommentDeletion::Missing => Err(Failure::value_error(
                StatusCode::NOT_FOUND,
                "Comment not found".into(),
            )),
        }
    };
    answer(write.await)
}

/// `resolve_task(ref, project_id=task.project_id)`: storage `get_task` in the dependent's
/// project (`storage/tasks/_read.py:19-46`). A reference holding a `#`, or a number, resolves
/// there; a UUID must name a task of that project; any other text names no task.
async fn resolve_in(
    client: &Client,
    reference: &str,
    project: &Value,
) -> Result<Result<String, String>, Failure> {
    let reference = py_strip(reference);
    if reference.is_empty() {
        return Ok(Err("task_id must be non-empty".to_owned()));
    }
    let project = project.as_str().unwrap_or_default();
    if reference.contains('#') || py_isdigit(reference) {
        return scoped_reference(client, reference, project)
            .await
            .map_err(internal);
    }
    let Ok(id) = Uuid::parse_str(reference) else {
        return Ok(Err(format!("Task {reference} not found")));
    };
    let found = client
        .query_opt(
            "SELECT id::text FROM tasks WHERE id = $1 AND project_id = $2::text::uuid",
            &[&id, &project],
        )
        .await
        .map_err(internal)?;
    match found {
        Some(row) => Ok(Ok(row.try_get(0).map_err(internal)?)),
        None => Ok(Err(format!("Task {reference} not found in project"))),
    }
}

/// A required request body (`body::required`) bound as FastAPI binds a pydantic model,
/// collecting every field error. A refusal answers the `Validation` class's 400 with FastAPI's
/// `detail` list unchanged, where Python answers 422 (`docs/contracts/domain-errors.md:121-124`).
struct JsonBody {
    fields: Map<String, Value>,
    errors: Vec<Value>,
}

impl JsonBody {
    fn of(headers: &HeaderMap, bytes: &[u8]) -> Result<Self, Failure> {
        Ok(Self {
            fields: body::required(headers, bytes)?,
            errors: Vec::new(),
        })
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

    /// The body's fields outside `declared`, sorted (`model_extra` under `extra="allow"`).
    fn extras(&self, declared: &[&str]) -> Vec<String> {
        let mut extras: Vec<String> = self
            .fields
            .keys()
            .filter(|key| !declared.contains(&key.as_str()))
            .cloned()
            .collect();
        extras.sort();
        extras
    }

    /// `int | None`: a null is `Some(None)`.
    fn nullable_int(&mut self, name: &str) -> Option<Option<i64>> {
        match self.fields.get(name)? {
            Value::Null => Some(None),
            _ => self.int(name).map(Some),
        }
    }

    /// `task_type: str | None` whose validator passes a null through.
    fn nullable_task_type(&mut self) -> Option<Option<String>> {
        match self.fields.get("task_type")? {
            Value::Null => Some(None),
            _ => self.task_type().map(Some),
        }
    }

    /// `list[str]` with a default: a null is refused.
    fn list(&mut self, name: &str) -> Option<Vec<String>> {
        if self.fields.get(name) == Some(&Value::Null) {
            self.refuse(
                "list_type",
                json!(["body", name]),
                "Input should be a valid list",
                &Value::Null,
                None,
            );
            return None;
        }
        self.strings(name).flatten()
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
        Err(body::invalid(self.errors))
    }
}

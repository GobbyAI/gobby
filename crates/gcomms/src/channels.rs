//! Dormant channel tools and routes over the owner of stored channels: Python's
//! `list_channels`, `add_channel`, `remove_channel` and `set_channel_project`
//! (`src/gobby/mcp_proxy/tools/communications.py:462-634`) and `/api/comms/channels`
//! (`src/gobby/servers/routes/communications.py:185-275`).

use std::sync::Arc;

use axum::extract::rejection::JsonRejection;
use axum::extract::{FromRequest, Path, Request, State};
use axum::http::StatusCode;
use axum::http::request::Parts;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, put};
use axum::{Json, Router};
use gobby_core::admission::{self, Admission, Caller};
use gobby_core::domain_error::http::python;
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::mcp::{ToolContext, ToolDefinition, ToolError, ToolFamily, ToolServer};
use gobby_core::route_family::BoxFut;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::attachment_send::operator::{OperatorDirectory, require_channel_admin};
use crate::http::admit;
use crate::mcp::{CommsTools, SERVER_DESCRIPTION};
use crate::runtime::python_repr;

const FAILED: &str = "The channel request failed";

/// Why a channel request did not succeed. No text repeats a configuration or secret value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChannelError {
    NotFound,
    /// The input is refused, with the text to answer.
    Refused(String),
    /// Another channel stands in the way, with the text to answer.
    Conflict(String),
    /// The store failed or the daemon lost its lease.
    Failed,
}

pub type ChannelCall<'a, T> = BoxFut<'a, Result<T, ChannelError>>;

/// The channel a removal names.
pub enum ChannelRef {
    Id(Uuid),
    Name(String),
}

/// Who adds a channel. An agent may use only credentials that the same call gives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddedBy {
    Agent,
    Operator,
}

/// A channel to add.
#[derive(Deserialize)]
pub struct NewChannel {
    pub channel_type: String,
    pub name: String,
    #[serde(default)]
    pub config: Map<String, Value>,
    pub secrets: Option<Map<String, Value>>,
}

/// The changes of one `PUT`. An absent field keeps its stored value.
#[derive(Deserialize)]
pub struct ChannelUpdate {
    pub name: Option<String>,
    pub config: Option<Map<String, Value>>,
    pub enabled: Option<bool>,
    pub secrets: Option<Map<String, Value>>,
}

/// The owner of stored channels and their adapters. A channel answer is Python's
/// `channel_to_dict` with plain credentials masked; its `init_error` is redacted and bounded.
pub trait CommsChannels: Send + Sync {
    fn list(&self) -> ChannelCall<'_, Vec<Map<String, Value>>>;
    fn add(&self, channel: NewChannel, by: AddedBy) -> ChannelCall<'_, Map<String, Value>>;
    fn update(&self, id: Uuid, update: ChannelUpdate) -> ChannelCall<'_, Map<String, Value>>;
    fn remove(&self, channel: ChannelRef) -> ChannelCall<'_, ()>;
    /// Sets the project of the channel's responder and answers the tool's four fields.
    fn set_project(&self, channel: String, project: String) -> ChannelCall<'_, Map<String, Value>>;
    /// Python's `get_channel_status` of the stored channel `id`.
    fn status(&self, id: Uuid) -> ChannelCall<'_, Map<String, Value>>;
}

/// The dormant channel tools, separate from the registered communications family.
pub struct ChannelTools {
    channels: Arc<dyn CommsChannels>,
    directory: Arc<dyn OperatorDirectory>,
}

impl ChannelTools {
    /// Constructs the tool family against the channel owner and the installed definitions.
    pub fn new(channels: Arc<dyn CommsChannels>, directory: Arc<dyn OperatorDirectory>) -> Self {
        Self {
            channels,
            directory,
        }
    }
}

#[derive(Deserialize, JsonSchema)]
struct ListArgs {}

#[derive(Deserialize, JsonSchema)]
struct AddArgs {
    channel_type: String,
    name: String,
    config: Map<String, Value>,
    secrets: Option<Map<String, Value>>,
}

#[derive(Deserialize, JsonSchema)]
struct RemoveArgs {
    name: String,
}

#[derive(Deserialize, JsonSchema)]
struct ProjectArgs {
    channel: String,
    project: String,
}

impl ToolFamily for ChannelTools {
    fn server(&self) -> ToolServer {
        let channels = Arc::clone(&self.channels);
        let list = ToolDefinition::new(
            "list_channels",
            "List configured communication channels and their status.",
            move |_: ToolContext, _: ListArgs| {
                let channels = Arc::clone(&channels);
                async move { Ok::<Value, ToolError>(list_tool(&*channels).await) }
            },
        )
        .read_only(true);
        let (channels, directory) = (Arc::clone(&self.channels), Arc::clone(&self.directory));
        let add = ToolDefinition::new(
            "add_channel",
            "Add a new communication channel.",
            move |context: ToolContext, args: AddArgs| {
                let (channels, directory) = (Arc::clone(&channels), Arc::clone(&directory));
                async move {
                    Ok::<Value, ToolError>(add_tool(&*channels, &*directory, &context, args).await)
                }
            },
        );
        let (channels, directory) = (Arc::clone(&self.channels), Arc::clone(&self.directory));
        let remove = ToolDefinition::new(
            "remove_channel",
            "Remove a communication channel.",
            move |context: ToolContext, args: RemoveArgs| {
                let (channels, directory) = (Arc::clone(&channels), Arc::clone(&directory));
                async move {
                    Ok::<Value, ToolError>(
                        remove_tool(&*channels, &*directory, &context, args).await,
                    )
                }
            },
        );
        let (channels, directory) = (Arc::clone(&self.channels), Arc::clone(&self.directory));
        let project = ToolDefinition::new(
            "set_channel_project",
            "Set a channel's default Gobby project by UUID or exact project name. \
             The next responder turn switches to that project.",
            move |context: ToolContext, args: ProjectArgs| {
                let (channels, directory) = (Arc::clone(&channels), Arc::clone(&directory));
                async move {
                    Ok::<Value, ToolError>(
                        project_tool(&*channels, &*directory, &context, args).await,
                    )
                }
            },
        );
        ToolServer::new(
            CommsTools::SERVER,
            SERVER_DESCRIPTION,
            vec![list, add, remove, project],
        )
    }
}

fn refusal(error: &str) -> Value {
    json!({"success": false, "error": error})
}

fn tool_error(error: ChannelError, missing: &str) -> Value {
    match error {
        ChannelError::NotFound => refusal(&format!("Channel {missing} not found")),
        ChannelError::Refused(text) | ChannelError::Conflict(text) => refusal(&text),
        ChannelError::Failed => refusal(FAILED),
    }
}

async fn list_tool(channels: &dyn CommsChannels) -> Value {
    let listed = match channels.list().await {
        Ok(listed) => listed,
        Err(error) => return tool_error(error, ""),
    };
    let mut answers = Vec::with_capacity(listed.len());
    for channel in listed {
        let id = channel.get("id").and_then(Value::as_str);
        let Some(id) = id.and_then(|id| id.parse().ok()) else {
            continue;
        };
        let status = match channels.status(id).await {
            Ok(status) => status,
            // Removed since the list was read.
            Err(ChannelError::NotFound) => continue,
            Err(error) => return tool_error(error, ""),
        };
        let config = &channel["config_json"];
        answers.push(json!({
            "id": id,
            "name": channel["name"],
            "type": channel["channel_type"],
            "enabled": channel["enabled"],
            "status": status,
            "operator_project_id": config.get("operator_project_id"),
            "project_id": config.pointer("/responder/project_id"),
        }));
    }
    json!({"channels": answers})
}

async fn add_tool(
    channels: &dyn CommsChannels,
    directory: &dyn OperatorDirectory,
    context: &ToolContext,
    args: AddArgs,
) -> Value {
    if let Err(error) = require_channel_admin(directory, context.session_id.as_deref()).await {
        return refusal(&error);
    }
    let new = NewChannel {
        channel_type: args.channel_type,
        name: args.name,
        config: args.config,
        secrets: args.secrets,
    };
    let channel = match channels.add(new, AddedBy::Agent).await {
        Ok(channel) => channel,
        Err(error) => return tool_error(error, ""),
    };
    let mut answer = json!({
        "channel_id": channel["id"],
        "active": channel["active"],
        "init_error": channel["init_error"],
    });
    if channel["active"] != true {
        answer["success"] = json!(false);
    }
    answer["channel"] = Value::Object(channel);
    answer
}

async fn remove_tool(
    channels: &dyn CommsChannels,
    directory: &dyn OperatorDirectory,
    context: &ToolContext,
    args: RemoveArgs,
) -> Value {
    if let Err(error) = require_channel_admin(directory, context.session_id.as_deref()).await {
        return refusal(&error);
    }
    let missing = python_repr(&args.name);
    match channels.remove(ChannelRef::Name(args.name)).await {
        Ok(()) => json!({}),
        Err(error) => tool_error(error, &missing),
    }
}

async fn project_tool(
    channels: &dyn CommsChannels,
    directory: &dyn OperatorDirectory,
    context: &ToolContext,
    args: ProjectArgs,
) -> Value {
    if let Err(error) = require_channel_admin(directory, context.session_id.as_deref()).await {
        return refusal(&error);
    }
    let missing = format!("'{}'", args.channel);
    match channels.set_project(args.channel, args.project).await {
        Ok(answer) => Value::Object(answer),
        Err(error) => tool_error(error, &missing),
    }
}

/// Constructs the dormant channel routes without mounting them in the daemon.
pub fn channel_router(channels: Arc<dyn CommsChannels>) -> Router {
    Router::new()
        .route(
            "/api/comms/channels",
            get(list_channels).post(create_channel),
        )
        .route(
            "/api/comms/channels/{channel_id}",
            put(update_channel).delete(remove_channel),
        )
        .route(
            "/api/comms/channels/{channel_id}/status",
            get(channel_status),
        )
        .with_state(channels)
}

type Channels = State<Arc<dyn CommsChannels>>;

/// The list also answers agent bearers, as Python's agent matrix does.
async fn list_channels(State(channels): Channels, request: Request) -> Response {
    let (parts, _) = request.into_parts();
    let agent = matches!(admission::of(&parts), Admission::Admitted(Caller::Agent(_)));
    if !agent && let Err(refusal) = admit(&parts) {
        return refusal.into_response();
    }
    match channels.list().await {
        Ok(listed) => Json(listed).into_response(),
        Err(error) => failure(error, "communications.list_channels"),
    }
}

/// Python answers every failure to add a channel with one text.
async fn create_channel(State(channels): Channels, request: Request) -> Response {
    let body: NewChannel = match admitted_body(request).await {
        Ok(body) => body,
        Err(response) => return *response,
    };
    match channels.add(body, AddedBy::Operator).await {
        Ok(channel) => Json(channel).into_response(),
        Err(_) => detail(StatusCode::BAD_REQUEST, "Invalid channel configuration"),
    }
}

async fn update_channel(
    State(channels): Channels,
    Path(channel_id): Path<String>,
    request: Request,
) -> Response {
    let body: ChannelUpdate = match admitted_body(request).await {
        Ok(body) => body,
        Err(response) => return *response,
    };
    let result = match channel_id.parse() {
        Ok(id) => channels.update(id, body).await,
        Err(_) => Err(ChannelError::NotFound),
    };
    answer(result, "communications.update_channel")
}

async fn remove_channel(
    State(channels): Channels,
    Path(channel_id): Path<String>,
    request: Request,
) -> Response {
    let (parts, _) = request.into_parts();
    if let Err(refusal) = admit(&parts) {
        return refusal.into_response();
    }
    let result = match channel_id.parse() {
        Ok(id) => channels.remove(ChannelRef::Id(id)).await,
        Err(_) => Err(ChannelError::NotFound),
    };
    match result {
        Ok(()) => Json(json!({"status": "ok", "deleted": channel_id})).into_response(),
        Err(error) => failure(error, "communications.delete_channel"),
    }
}

async fn channel_status(
    State(channels): Channels,
    Path(channel_id): Path<String>,
    request: Request,
) -> Response {
    let (parts, _) = request.into_parts();
    if let Err(refusal) = admit(&parts) {
        return refusal.into_response();
    }
    let result = match channel_id.parse() {
        Ok(id) => channels.status(id).await,
        Err(_) => Err(ChannelError::NotFound),
    };
    answer(result, "communications.channel_status")
}

/// Admits the caller, then reads the body as FastAPI validates it.
async fn admitted_body<T: DeserializeOwned>(request: Request) -> Result<T, Box<Response>> {
    let (parts, body): (Parts, _) = request.into_parts();
    if let Err(refusal) = admit(&parts) {
        return Err(Box::new(refusal.into_response()));
    }
    let body = Json::<T>::from_request(Request::from_parts(parts, body), &()).await;
    body.map(|Json(body)| body).map_err(|error: JsonRejection| {
        // The rejection's own text can repeat a value of the body.
        tracing::debug!(status = %error.status(), "a channel request body was refused");
        Box::new(detail(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Invalid request body",
        ))
    })
}

fn answer(result: Result<Map<String, Value>, ChannelError>, operation: &'static str) -> Response {
    match result {
        Ok(channel) => Json(channel).into_response(),
        Err(error) => failure(error, operation),
    }
}

fn failure(error: ChannelError, operation: &'static str) -> Response {
    match error {
        ChannelError::NotFound => detail(StatusCode::NOT_FOUND, "Channel not found"),
        ChannelError::Refused(text) => detail(StatusCode::BAD_REQUEST, &text),
        ChannelError::Conflict(text) => detail(StatusCode::CONFLICT, &text),
        ChannelError::Failed => {
            let error = DomainError::new(DomainErrorClass::Internal, operation);
            let (status, body) = python::internal_500(&error);
            (status, Json(body)).into_response()
        }
    }
}

fn detail(status: StatusCode, error: &str) -> Response {
    (status, Json(json!({"detail": error}))).into_response()
}

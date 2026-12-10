//! The native `gobby-sessions` tools. The read tools are ported from Python's
//! `mcp_proxy/tools/sessions/_crud.py` `get_session` and `get_current_session`.
//!
//! The argument structs carry no doc comments and accept unknown fields, so their
//! generated input schemas equal the recorded Python schemas byte for byte.

use std::sync::Arc;

use gobby_core::mcp::{ToolContext, ToolDefinition, ToolError, ToolFamily, ToolServer};
use gobby_core::postgres_pool::{Pool, TransactionError};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::composer::ComposerReleasePort;
use crate::lookup::find_current;
use crate::model::McpSession;
use crate::ports::{ProjectScope, TaskRead};
use crate::refs::{SessionReference, resolve_session_ref};
use crate::status_line::{TranscriptFlush, TranscriptFlusher};
use crate::store::session_row;
use crate::transcript_service::TranscriptHost;

mod control;
mod handoff;
mod transcripts;
mod writes;

pub const SERVER: &str = "gobby-sessions";
const SERVER_DESCRIPTION: &str =
    "Session management and message querying - CRUD, retrieval, search";

const GET_SESSION: &str = "Get session details by ID. Accepts <project>#N, local #N, UUID, or prefix. Use the session_id from your injected context.";
const GET_CURRENT_SESSION: &str =
    "Get YOUR current session ID - the CORRECT way to look up your session.

Use this when session_id wasn't in your injected context. Pass your external_id
(from transcript path or GOBBY_SESSION_ID env) and source (claude, grok, codex, droid, agy).

DO NOT use list_sessions to find your session - it won't work with multiple active sessions.";

/// The Sessions tools over the shared pool, the Tasks read port and the transcript owner.
pub struct SessionsTools {
    pool: Arc<Pool>,
    tasks: Arc<dyn TaskRead>,
    flusher: Arc<TranscriptFlusher>,
    composer_release: Option<ComposerReleasePort>,
    transcripts: Option<Arc<TranscriptHost>>,
}

impl SessionsTools {
    pub fn new(pool: Arc<Pool>, tasks: Arc<dyn TaskRead>) -> Self {
        Self {
            pool,
            tasks,
            flusher: Arc::new(|_| Box::pin(async { TranscriptFlush::Unavailable })),
            composer_release: None,
            transcripts: None,
        }
    }

    /// Bind the transcript service the HTTP routes share. Unbound, the tools use the
    /// family's.
    pub fn with_transcripts(mut self, host: Arc<TranscriptHost>) -> Self {
        self.transcripts = Some(host);
        self
    }

    pub fn with_composer_release(mut self, port: ComposerReleasePort) -> Self {
        self.composer_release = Some(port);
        self
    }

    /// Bind the owner that catches up a session's transcript before its status line is set.
    /// Without one, `set_status_line` refuses every line that is not blank.
    pub fn with_transcript_flusher(mut self, flusher: Arc<TranscriptFlusher>) -> Self {
        self.flusher = flusher;
        self
    }
}

#[derive(Deserialize, JsonSchema)]
struct GetSessionArgs {
    session_id: String,
}

#[derive(Deserialize, JsonSchema)]
struct GetCurrentSessionArgs {
    external_id: String,
    source: String,
}

impl ToolFamily for SessionsTools {
    fn server(&self) -> ToolServer {
        let (pool, tasks) = (Arc::clone(&self.pool), Arc::clone(&self.tasks));
        let get_session = ToolDefinition::new("get_session", GET_SESSION, move |ctx, args| {
            get_session(Arc::clone(&pool), Arc::clone(&tasks), ctx, args)
        })
        .read_only(true);
        let pool = Arc::clone(&self.pool);
        let get_current_session = ToolDefinition::new(
            "get_current_session",
            GET_CURRENT_SESSION,
            move |ctx, args| get_current_session(Arc::clone(&pool), ctx, args),
        )
        .read_only(true);
        let mut tools = vec![get_session, get_current_session];
        tools.extend(writes::tools(&self.pool, &self.flusher));
        tools.extend(handoff::tools(&self.pool));
        tools.extend(control::tools(&self.pool, self.composer_release.as_ref()));
        let pool = Arc::clone(&self.pool);
        tools.push(ToolDefinition::new(
            "get_session_messages",
            "Get messages for a session. Returns rendered messages with content blocks, paged by rendered group. Per-call usage and totals come from gobby-metrics:get_usage_ledger. Accepts <project>#N, local #N/N, UUID, or prefix for session_id.",
            move |ctx, args| crate::messages::get_session_messages(Arc::clone(&pool), ctx, args),
        ).read_only(true));
        let pool = Arc::clone(&self.pool);
        tools.push(ToolDefinition::new(
            "search_session_messages",
            "Search rendered transcript messages by substring. Accepts <project>#N, local #N/N, UUID, or prefix for session_id. Each call scans a bounded number of messages; when truncated, pass next_cursor back as cursor to continue.",
            move |ctx, args| crate::message_search::search_session_messages(Arc::clone(&pool), ctx, args),
        ).read_only(true));
        tools.extend(transcripts::tools(&self.pool, self.transcripts.clone()));
        ToolServer::new(SERVER, SERVER_DESCRIPTION, tools)
    }
}

pub(crate) fn failed(error: impl std::fmt::Display) -> ToolError {
    ToolError::Failed {
        code: "internal".into(),
        message: error.to_string(),
    }
}

/// The calling project as a uuid; an empty one is no project. A context project the
/// hub cannot compare as a uuid fails the lookup's statement in Python, so it fails
/// here.
pub(crate) fn context_project(ctx: &ToolContext) -> Result<Option<Uuid>, ToolError> {
    ctx.project_id
        .as_deref()
        .filter(|project| !project.is_empty())
        .map(|project| Uuid::try_parse(project).map_err(failed))
        .transpose()
}

async fn get_session(
    pool: Arc<Pool>,
    tasks: Arc<dyn TaskRead>,
    ctx: ToolContext,
    args: GetSessionArgs,
) -> Result<Value, ToolError> {
    let project = context_project(&ctx)?;
    let reference = args.session_id.as_str();
    let row = pool
        .transaction(None, async |tx| {
            match resolve_session_ref(tx, reference, project).await? {
                SessionReference::Found(id) => session_row(tx, id).await,
                _ => Ok::<_, TransactionError>(None),
            }
        })
        .await
        .map_err(failed)?;
    let Some(row) = row else {
        return Ok(json!({"error": format!("Session {reference} not found"), "found": false}));
    };
    // Task attribution is read after the session transaction has closed.
    let mut refs = tasks
        .task_refs_by_session(&[row.id], ProjectScope::Unconfined)
        .await
        .map_err(|error| failed(error.message()))?;
    let session = McpSession::from_row(&row, refs.remove(&row.id).unwrap_or_default());
    let mut reply = serde_json::Map::from_iter([("found".to_owned(), Value::Bool(true))]);
    match serde_json::to_value(session).map_err(failed)? {
        Value::Object(fields) => reply.extend(fields),
        _ => return Err(failed("session projection is not an object")),
    }
    Ok(Value::Object(reply))
}

async fn get_current_session(
    pool: Arc<Pool>,
    ctx: ToolContext,
    args: GetCurrentSessionArgs,
) -> Result<Value, ToolError> {
    let Some(project) = context_project(&ctx)? else {
        return Ok(json!({"error": "Could not determine project_id (not in a gobby project?)"}));
    };
    let (external_id, source) = (args.external_id.as_str(), args.source.as_str());
    let row = pool
        .transaction(None, async |tx| {
            find_current(tx, external_id, project, source).await
        })
        .await
        .map_err(failed)?;
    Ok(match row {
        None => json!({
            "found": false,
            "error": "Session not found",
            "lookup": {"external_id": external_id, "source": source, "project_id": project},
        }),
        Some(row) => json!({
            "found": true,
            "session_id": row.id,
            "project_id": row.project_id,
            "status": row.status,
            "agent_run_id": row.agent_run_id,
        }),
    })
}

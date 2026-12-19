//! The native `gobby-sessions` tools. The read tools are ported from Python's
//! `mcp_proxy/tools/sessions/_crud.py` and `_commits.py`.
//!
//! The argument structs carry no doc comments and accept unknown fields, so their
//! generated input schemas equal the recorded Python schemas byte for byte.

use std::fmt::Display;
use std::sync::Arc;

use gobby_core::domain_error::DomainError;
use gobby_core::machine::MachineIdError;
use gobby_core::mcp::{ToolContext, ToolDefinition, ToolError, ToolFamily, ToolServer};
use gobby_core::postgres_pool::{Pool, TransactionError};
use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::composer::ComposerReleasePort;
use crate::git_views::{self, CheckoutRead};
use crate::list::{self, McpListFilters, list_mcp_sessions};
use crate::lookup::find_current;
use crate::model::McpSession;
use crate::owner::OwnerChannelPort;
use crate::ports::{ProjectScope, SessionTerminalsPort, TaskRead};
use crate::readonly_query::{self, DEFAULT_ROW_LIMIT};
use crate::refs::{SessionReference, resolve_session_ref};
use crate::status_line::{TranscriptFlush, TranscriptFlusher};
use crate::store::session_row;
use crate::transcript_service::TranscriptHost;
use crate::usage::usage_breakdown;

mod control;
mod handoff;
mod transcripts;
mod writes;

pub(crate) use transcripts::Transcripts;

pub const SERVER: &str = "gobby-sessions";
/// The server description every `gobby-sessions` contributor must register.
pub const SERVER_DESCRIPTION: &str =
    "Session management and message querying - CRUD, retrieval, search";

const GET_SESSION: &str = "Get session details by ID. Accepts <project>#N, local #N, UUID, or prefix. Use the session_id from your injected context.";
const GET_CURRENT_SESSION: &str =
    "Get YOUR current session ID - the CORRECT way to look up your session.

Use this when session_id wasn't in your injected context. Pass your external_id
(from transcript path or GOBBY_SESSION_ID env) and source (claude, grok, codex, droid, agy).

DO NOT use list_sessions to find your session - it won't work with multiple active sessions.";
const LIST_SESSIONS: &str = r#"List sessions with optional filtering.

WARNING: Do NOT use this to find your own session_id!
- `list_sessions(status="active", limit=1)` will NOT reliably return YOUR session
- Multiple sessions can be active simultaneously (parallel agents, multiple terminals)
- Use `get_current_session(external_id, source)` instead - it uses your unique session key

This tool is for browsing/listing sessions, not for self-identification."#;
const SESSION_STATS: &str = "Get session statistics for a project.";
const GET_USAGE_BREAKDOWN: &str =
    "Get token usage breakdown by source (CLI adapter) and model over a time period.";
const GET_SESSION_COMMITS: &str = "Get git commits made during a session timeframe. Accepts <project>#N, local #N/N, UUID, or prefix for session_id.";
const QUERY_READONLY: &str = "Run one read-only SELECT or WITH on the daemon database. Postgres enforces READ ONLY and a 5-second statement timeout. Rows are capped at `limit` (default 200, max 2000). Credential tables and columns (secrets, API keys, auth sessions, password hashes, webhook and signing secrets) are refused. Bind values through `params` with %s.";

/// Reads this daemon's machine ID, at the call that needs it.
pub type LocalMachine = fn() -> Result<String, MachineIdError>;

/// The Sessions tools over the shared pool, their owners' read ports and the transcript owner.
#[derive(Clone)]
pub struct SessionsTools {
    pool: Arc<Pool>,
    tasks: Arc<dyn TaskRead>,
    checkouts: Arc<dyn CheckoutRead>,
    machine: LocalMachine,
    flusher: Arc<TranscriptFlusher>,
    transcripts: Option<Arc<TranscriptHost>>,
    composer_release: Option<ComposerReleasePort>,
    owner_channel: Option<OwnerChannelPort>,
    terminals: Option<SessionTerminalsPort>,
}

impl SessionsTools {
    pub fn new(
        pool: Arc<Pool>,
        tasks: Arc<dyn TaskRead>,
        checkouts: Arc<dyn CheckoutRead>,
        machine: LocalMachine,
    ) -> Self {
        Self {
            pool,
            tasks,
            checkouts,
            machine,
            flusher: Arc::new(|_| Box::pin(async { TranscriptFlush::Unavailable })),
            transcripts: None,
            composer_release: None,
            owner_channel: None,
            terminals: None,
        }
    }

    /// Bind the channel to the machines that own remote sessions. Unbound, a remote owner
    /// gets the explicit owner-unavailable answer.
    pub fn with_owner_channel(mut self, port: OwnerChannelPort) -> Self {
        self.owner_channel = Some(port);
        self
    }

    /// The bound owner channel, if any.
    pub fn owner_channel(&self) -> Option<&OwnerChannelPort> {
        self.owner_channel.as_ref()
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

    /// Bind the terminal owner that registration's revival binds through. Unbound, revival
    /// binds no terminal.
    pub fn with_terminals(mut self, port: SessionTerminalsPort) -> Self {
        self.terminals = Some(port);
        self
    }

    /// Bind the owner that catches up a session's transcript before its status line is set.
    /// Without one, `set_status_line` refuses every line that is not blank.
    pub fn with_transcript_flusher(mut self, flusher: Arc<TranscriptFlusher>) -> Self {
        self.flusher = flusher;
        self
    }

    /// A read-only tool that runs `handler` over its own copy of these services.
    fn read<Req, Fut>(
        &self,
        name: &'static str,
        description: &'static str,
        handler: fn(Self, ToolContext, Req) -> Fut,
    ) -> ToolDefinition
    where
        Req: serde::de::DeserializeOwned + JsonSchema + Send + 'static,
        Fut: Future<Output = Result<Value, ToolError>> + Send + 'static,
    {
        let tools = self.clone();
        ToolDefinition::new(name, description, move |ctx, args| {
            handler(tools.clone(), ctx, args)
        })
        .read_only(true)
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

#[derive(Deserialize, JsonSchema)]
#[schemars(extend("required" = []))]
struct ListSessionsArgs {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "String")]
    project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "String")]
    status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "String")]
    source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "String")]
    machine_id: Option<String>,
    #[serde(default = "twenty")]
    #[schemars(schema_with = "integer")]
    limit: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "String")]
    agent_type: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[schemars(extend("required" = []))]
struct SessionStatsArgs {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "String")]
    project_id: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[schemars(extend("required" = []))]
struct GetUsageBreakdownArgs {
    #[serde(default = "one")]
    #[schemars(schema_with = "integer")]
    days: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "String")]
    project_id: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
struct GetSessionCommitsArgs {
    session_id: String,
    #[serde(default = "twenty")]
    #[schemars(schema_with = "integer")]
    max_commits: i64,
}

#[derive(Deserialize, JsonSchema)]
struct QueryReadonlyArgs {
    sql: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "array")]
    params: Option<Vec<Value>>,
    // Any JSON value: the tool itself refuses one that is not an integer.
    #[serde(default = "default_row_limit")]
    #[schemars(schema_with = "integer")]
    limit: Value,
}

fn default_row_limit() -> Value {
    json!(DEFAULT_ROW_LIMIT)
}

/// Python's schema for a list of any values.
fn array(_: &mut SchemaGenerator) -> Schema {
    json_schema!({"type": "array"})
}

fn one() -> i64 {
    1
}

pub(crate) fn twenty() -> i64 {
    20
}

/// Python's integer schema, which names no width.
pub(crate) fn integer(_: &mut SchemaGenerator) -> Schema {
    json_schema!({"type": "integer"})
}

impl ToolFamily for SessionsTools {
    fn server(&self) -> ToolServer {
        let mut tools = vec![
            self.read("get_session", GET_SESSION, get_session),
            self.read(
                "get_current_session",
                GET_CURRENT_SESSION,
                get_current_session,
            ),
            self.read("list_sessions", LIST_SESSIONS, list_sessions),
            self.read("session_stats", SESSION_STATS, session_stats),
            self.read(
                "get_usage_breakdown",
                GET_USAGE_BREAKDOWN,
                get_usage_breakdown,
            ),
            self.read(
                "get_session_commits",
                GET_SESSION_COMMITS,
                get_session_commits,
            ),
            // Python registers this one without the read-only mark.
            ToolDefinition::new("query_readonly", QUERY_READONLY, {
                let pool = Arc::clone(&self.pool);
                move |_: ToolContext, args: QueryReadonlyArgs| {
                    let pool = Arc::clone(&pool);
                    async move {
                        let params = args.params.unwrap_or_default();
                        readonly_query::query_readonly(&pool, &args.sql, &params, Some(&args.limit))
                            .await
                            .map_err(domain_failed)
                    }
                }
            }),
        ];
        tools.extend(writes::tools(
            &self.pool,
            &self.flusher,
            self.terminals.as_ref(),
        ));
        let transcripts = Transcripts::new(Arc::clone(&self.pool), self.transcripts.clone());
        tools.extend(handoff::tools(&transcripts));
        tools.extend(control::tools(&self.pool, self.composer_release.as_ref()));
        let message_reader = transcripts.clone();
        tools.push(ToolDefinition::new(
            "get_session_messages",
            "Get messages for a session. Returns rendered messages with content blocks, paged by rendered group. Per-call usage and totals come from gobby-metrics:get_usage_ledger. Accepts <project>#N, local #N/N, UUID, or prefix for session_id.",
            move |ctx, args| crate::messages::get_session_messages(message_reader.clone(), ctx, args),
        ).read_only(true));
        let message_search = transcripts.clone();
        tools.push(ToolDefinition::new(
            "search_session_messages",
            "Search rendered transcript messages by substring. Accepts <project>#N, local #N/N, UUID, or prefix for session_id. Each call scans a bounded number of messages; when truncated, pass next_cursor back as cursor to continue.",
            move |ctx, args| crate::message_search::search_session_messages(message_search.clone(), ctx, args),
        ).read_only(true));
        tools.extend(transcripts::tools(transcripts));
        ToolServer::new(SERVER, SERVER_DESCRIPTION, tools)
    }
}

pub(crate) fn failed(error: impl Display) -> ToolError {
    ToolError::Failed {
        code: "internal".into(),
        message: error.to_string(),
    }
}

fn domain_failed(error: DomainError) -> ToolError {
    failed(error.message())
}

fn reply(body: impl Serialize) -> Result<Value, ToolError> {
    serde_json::to_value(body).map_err(failed)
}

/// An ID argument as a uuid; an empty one is no ID. One the hub cannot compare as a uuid
/// fails the statement in Python, so it fails here.
fn id(value: Option<&str>) -> Result<Option<Uuid>, ToolError> {
    value
        .filter(|id| !id.is_empty())
        .map(|id| Uuid::try_parse(id).map_err(failed))
        .transpose()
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
    tools: SessionsTools,
    ctx: ToolContext,
    args: GetSessionArgs,
) -> Result<Value, ToolError> {
    let project = id(ctx.project_id.as_deref())?;
    let reference = args.session_id.as_str();
    let row = tools
        .pool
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
    let mut refs = tools
        .tasks
        .task_refs_by_session(&[row.id], ProjectScope::Unconfined)
        .await
        .map_err(domain_failed)?;
    let session = McpSession::from_row(&row, refs.remove(&row.id).unwrap_or_default());
    let mut found = serde_json::Map::from_iter([("found".to_owned(), Value::Bool(true))]);
    match reply(session)? {
        Value::Object(fields) => found.extend(fields),
        _ => return Err(failed("session projection is not an object")),
    }
    Ok(Value::Object(found))
}

async fn get_current_session(
    tools: SessionsTools,
    ctx: ToolContext,
    args: GetCurrentSessionArgs,
) -> Result<Value, ToolError> {
    let Some(project) = id(ctx.project_id.as_deref())? else {
        return Ok(json!({"error": "Could not determine project_id (not in a gobby project?)"}));
    };
    let (external_id, source) = (args.external_id.as_str(), args.source.as_str());
    let row = tools
        .pool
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

async fn list_sessions(
    tools: SessionsTools,
    _: ToolContext,
    args: ListSessionsArgs,
) -> Result<Value, ToolError> {
    // The reply names the filters as the caller spelled them.
    let asked = json!({
        "project_id": args.project_id,
        "status": args.status,
        "source": args.source,
        "machine_id": args.machine_id,
        "agent_type": args.agent_type,
    });
    let filters = McpListFilters {
        project_id: id(args.project_id.as_deref())?,
        status: args.status,
        source: args.source,
        machine_id: id(args.machine_id.as_deref())?,
        agent_type: args.agent_type,
    };
    let limit = u32::try_from(args.limit).map_err(failed)?;
    let page = list_mcp_sessions(&tools.pool, &filters, limit, &*tools.tasks)
        .await
        .map_err(domain_failed)?;
    let mut page = reply(page)?;
    page["filters"] = asked;
    Ok(page)
}

async fn session_stats(
    tools: SessionsTools,
    _: ToolContext,
    args: SessionStatsArgs,
) -> Result<Value, ToolError> {
    let stats = list::session_stats(&tools.pool, id(args.project_id.as_deref())?)
        .await
        .map_err(domain_failed)?;
    let mut stats = reply(stats)?;
    stats["project_id"] = json!(args.project_id);
    Ok(stats)
}

async fn get_usage_breakdown(
    tools: SessionsTools,
    _: ToolContext,
    args: GetUsageBreakdownArgs,
) -> Result<Value, ToolError> {
    let project = id(args.project_id.as_deref())?;
    let days = u32::try_from(args.days.clamp(1, 365)).map_err(failed)?;
    let usage = tools
        .pool
        .transaction(None, async |tx| usage_breakdown(tx, project, days).await)
        .await
        .map_err(failed)?;
    reply(usage)
}

async fn get_session_commits(
    tools: SessionsTools,
    ctx: ToolContext,
    args: GetSessionCommitsArgs,
) -> Result<Value, ToolError> {
    let project = id(ctx.project_id.as_deref())?;
    let machine = (tools.machine)().map_err(failed)?;
    let machine = Uuid::try_parse(&machine).map_err(failed)?;
    let channel = tools.owner_channel().map(|port| &*port.0);
    let commits = git_views::session_commits(
        &tools.pool,
        &args.session_id,
        project,
        machine,
        args.max_commits,
        &*tools.checkouts,
        channel,
    )
    .await
    .map_err(domain_failed)?;
    reply(commits)
}

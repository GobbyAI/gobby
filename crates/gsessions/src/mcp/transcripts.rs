//! `get_transcript_status` and `restore_session_transcript`, ported from Python's
//! `mcp_proxy/tools/sessions/_transcripts.py`.
//!
//! Both tools refuse an absent caller and another machine's session before any stat, open
//! or write, and their error replies carry no path. Only operator credentials and unbound
//! daemon-owned work may choose a restore `target_path`.

use std::path::PathBuf;
use std::sync::Arc;

use gobby_core::family::ConfigEpoch;
use gobby_core::mcp::{LauncherScope, ToolCaller, ToolContext, ToolDefinition, ToolError};
use gobby_core::postgres_pool::{Pool, TransactionError};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{context_project, failed};
use crate::SESSIONS;
use crate::model::SessionRow;
use crate::refs::{SessionReference, resolve_session_ref};
use crate::store::session_row;
use crate::transcript_service::TranscriptHost;
use crate::transcripts::raw_read::regular_file_metadata;

const GET_TRANSCRIPT_STATUS: &str =
    "Check if a transcript archive exists for a session and get file stats.";
const RESTORE_SESSION_TRANSCRIPT: &str = "Restore a session transcript from the gzip archive to disk for CLI resume. Use when the CLI has purged the transcript file but you want to resume.";
const FOREIGN: &str = "Session belongs to another machine";

#[derive(Deserialize, JsonSchema)]
pub(super) struct GetTranscriptStatusArgs {
    session_id: String,
}

#[derive(Deserialize, JsonSchema)]
#[schemars(transform = super::writes::plain_types)]
pub(super) struct RestoreSessionTranscriptArgs {
    session_id: String,
    #[serde(default)]
    target_path: Option<String>,
}

/// The host the tools use: the one the registry was given, else the family's.
#[derive(Clone)]
pub(crate) struct Transcripts {
    pub(crate) pool: Arc<Pool>,
    host: Option<Arc<TranscriptHost>>,
}

impl Transcripts {
    pub(super) fn new(pool: Arc<Pool>, host: Option<Arc<TranscriptHost>>) -> Self {
        Self { pool, host }
    }

    pub(crate) fn host(&self) -> Option<(Arc<TranscriptHost>, Option<ConfigEpoch>)> {
        let services = SESSIONS.services();
        let host = self
            .host
            .clone()
            .or_else(|| services.and_then(|services| services.transcripts()))?;
        let config = services
            .map(|services| services.config_epoch())
            .or_else(|| host.config_epoch());
        Some((host, config))
    }
}

pub(super) fn tools(transcripts: Transcripts) -> Vec<ToolDefinition> {
    let status = transcripts.clone();
    vec![
        ToolDefinition::new(
            "get_transcript_status",
            GET_TRANSCRIPT_STATUS,
            move |ctx, args| get_transcript_status(status.clone(), ctx, args),
        )
        .read_only(true),
        ToolDefinition::new(
            "restore_session_transcript",
            RESTORE_SESSION_TRANSCRIPT,
            move |ctx, args| restore_session_transcript(transcripts.clone(), ctx, args),
        ),
    ]
}

fn refused(error_code: &str, error: &str) -> Value {
    json!({"success": false, "error_code": error_code, "error": error})
}

fn caller_unknown() -> Value {
    refused(
        "transcript_caller_unknown",
        "Transcript tools need a verified caller; none was resolved.",
    )
}

/// Whether `caller` may choose where a restore writes.
fn may_choose_target(caller: &ToolCaller) -> bool {
    match caller {
        ToolCaller::ApiKey { .. } | ToolCaller::Browser { .. } => true,
        ToolCaller::DaemonOwned {
            launcher: LauncherScope::Unbound { .. },
        } => true,
        ToolCaller::DaemonOwned {
            launcher: LauncherScope::Bound { .. },
        } => false,
        ToolCaller::Session { .. } | ToolCaller::Agent { .. } => false,
    }
}

/// Python's reference resolution, then the literal row. `Err` is the reply to return.
async fn resolve(
    pool: &Pool,
    ctx: &ToolContext,
    reference: &str,
) -> Result<Result<(Uuid, Option<SessionRow>), Value>, ToolError> {
    let project = context_project(ctx)?;
    pool.transaction(None, async |tx| {
        Ok::<_, TransactionError>(match resolve_session_ref(tx, reference, project).await? {
            SessionReference::Found(id) => Ok((id, session_row(tx, id).await?)),
            _ => Err(json!({"error": format!("Could not resolve session: {reference}")})),
        })
    })
    .await
    .map_err(failed)
}

async fn get_transcript_status(
    transcripts: Transcripts,
    ctx: ToolContext,
    args: GetTranscriptStatusArgs,
) -> Result<Value, ToolError> {
    if ctx.caller.is_none() {
        return Ok(caller_unknown());
    }
    let (id, row) = match resolve(&transcripts.pool, &ctx, &args.session_id).await? {
        Ok(found) => found,
        Err(reply) => return Ok(reply),
    };
    let session_id = id.to_string();
    let absent = json!({"exists": false, "session_id": session_id});
    let Some(row) = row.filter(|row| !row.external_id.is_empty()) else {
        return Ok(absent);
    };
    let (host, config) = transcripts
        .host()
        .ok_or_else(|| failed("transcript host unavailable"))?;
    let Ok(owned) = host.owned(row, config.as_ref()) else {
        return Ok(json!({"error": FOREIGN, "session_id": session_id}));
    };
    let archived = host
        .blocking(move || {
            let path = owned.archive_file()?;
            regular_file_metadata(&path).map(|metadata| (path, metadata.len()))
        })
        .await
        .map_err(failed)?;
    Ok(match archived {
        Some((path, size)) => json!({
            "exists": true,
            "session_id": session_id,
            "compressed_size": size,
            "archive_path": path,
        }),
        None => absent,
    })
}

async fn restore_session_transcript(
    transcripts: Transcripts,
    ctx: ToolContext,
    args: RestoreSessionTranscriptArgs,
) -> Result<Value, ToolError> {
    let Some(caller) = ctx.caller.as_ref() else {
        return Ok(caller_unknown());
    };
    let target = args.target_path.filter(|path| !path.is_empty());
    if target.is_some() && !may_choose_target(caller) {
        return Ok(refused(
            "restore_target_path_forbidden",
            "Only operator credentials may choose where a transcript is restored.",
        ));
    }
    let (id, row) = match resolve(&transcripts.pool, &ctx, &args.session_id).await? {
        Ok(found) => found,
        Err(reply) => return Ok(reply),
    };
    let session_id = id.to_string();
    let Some(row) = row.filter(|row| !row.external_id.is_empty()) else {
        return Ok(json!({
            "error": "Session not found or missing external_id",
            "session_id": session_id,
        }));
    };
    let (host, config) = transcripts
        .host()
        .ok_or_else(|| failed("transcript host unavailable"))?;
    let Ok(owned) = host.owned(row, config.as_ref()) else {
        return Ok(json!({"error": FOREIGN, "session_id": session_id}));
    };
    let chosen = target.is_some();
    let Some(destination) = target.or_else(|| {
        owned
            .row
            .transcript_path
            .clone()
            .filter(|path| !path.is_empty())
    }) else {
        return Ok(json!({"error": "No transcript_path for session", "session_id": session_id}));
    };
    let path = PathBuf::from(&destination);
    let restored = if chosen {
        owned.restore_chosen(&host, path).await
    } else {
        owned.restore_recorded(&host, path).await
    };
    match restored {
        Ok(outcome) => Ok(json!({
            "status": "restored",
            "session_id": session_id,
            "path": destination,
            "size": outcome.bytes,
        })),
        Err(_) => Ok(json!({
            "error": "No archive found or original file still exists",
            "session_id": session_id,
        })),
    }
}

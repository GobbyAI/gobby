use std::sync::Arc;

use gobby_core::mcp::{ToolContext, ToolDefinition, ToolError};
use gobby_core::postgres_pool::Pool;
use gobby_core::session_variables::mutate_in;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{context_project, failed};
use crate::composer::{ComposerReleasePort, SELF_RELEASE, is_self_release};
use crate::refs::resolve_session_ref;

const RELEASE_COMPOSER: &str = "Vouch that another session's composer is empty so automatic writes resume. Use after confirming the pane holds no draft or limit menu: a seat spawned before the composer ledger, or one held after a provider usage limit. A session cannot release its own composer.";
const MARK_LOOP_COMPLETE: &str = "Mark the autonomous loop as complete, preventing session chaining. Accepts <project>#N, local #N/N, UUID, or prefix for session_id.\n\nArgs:\n    session_id: (REQUIRED) Your session ID. Accepts <project>#N, local #N/N, UUID, or prefix. Get it from:\n        1. Your injected context (look for 'Session Ref: #N' or 'session_id: xxx')\n        2. Or call get_current_session(external_id, source) first";

#[derive(Deserialize, JsonSchema)]
struct SessionArgs {
    session_id: String,
}

pub(super) fn tools(pool: &Arc<Pool>, owner: Option<&ComposerReleasePort>) -> [ToolDefinition; 2] {
    let owner = owner.cloned();
    let (release_pool, complete_pool) = (Arc::clone(pool), Arc::clone(pool));
    [
        ToolDefinition::new("release_composer", RELEASE_COMPOSER, move |ctx, args| {
            release_composer(Arc::clone(&release_pool), owner.clone(), ctx, args)
        }),
        ToolDefinition::new(
            "mark_loop_complete",
            MARK_LOOP_COMPLETE,
            move |ctx, args| mark_loop_complete(Arc::clone(&complete_pool), ctx, args),
        ),
    ]
}

async fn target(
    pool: &Pool,
    ctx: &ToolContext,
    reference: &str,
) -> Result<Result<Uuid, String>, ToolError> {
    let project_id = context_project(ctx)?;
    let reference = reference.trim();
    let resolved = pool
        .transaction(None, async |tx| {
            resolve_session_ref(tx, reference, project_id).await
        })
        .await
        .map_err(failed)?;
    Ok(resolved.or_python_error(reference, project_id))
}

fn verified_caller(ctx: &ToolContext) -> Option<crate::composer::VerifiedComposerCaller> {
    use gobby_core::mcp::ToolCaller;

    let (session_id, project_id) = match ctx.caller.as_ref()? {
        ToolCaller::Session {
            session_id,
            project_id,
            ..
        }
        | ToolCaller::Agent {
            session_id,
            project_id,
            ..
        } => (session_id, project_id),
        _ => return None,
    };
    let session = Uuid::parse_str(session_id).ok()?;
    let project = Uuid::parse_str(project_id).ok()?;
    if Uuid::parse_str(ctx.session_id.as_deref()?.trim()).ok()? != session
        || Uuid::parse_str(ctx.project_id.as_deref()?).ok()? != project
    {
        return None;
    }
    Some(crate::composer::VerifiedComposerCaller { session, project })
}

async fn release_composer(
    pool: Arc<Pool>,
    owner: Option<ComposerReleasePort>,
    ctx: ToolContext,
    args: SessionArgs,
) -> Result<Value, ToolError> {
    let Some(owner) = owner else {
        return Ok(json!({
            "success": false,
            "error": "Daemon-tracked terminal service is unavailable",
            "error_code": "terminal_service_unavailable",
        }));
    };
    let session_id = match target(&pool, &ctx, &args.session_id).await? {
        Ok(id) => id.to_string(),
        Err(error) => {
            return Ok(
                json!({"success": false, "error": error, "error_code": "session_not_found"}),
            );
        }
    };
    let caller = ctx
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|caller| !caller.is_empty());
    if is_self_release(caller, &session_id) {
        return Ok(json!({
            "success": false,
            "error": SELF_RELEASE,
            "error_code": "self_release",
        }));
    }
    match owner
        .0
        .release_verified(&session_id, caller, verified_caller(&ctx))
        .await
    {
        Ok(terminal_id) => {
            Ok(json!({"success": true, "session_id": session_id, "terminal_id": terminal_id}))
        }
        Err(error) => {
            let code = error
                .detail()
                .and_then(|detail| detail["error_code"].as_str());
            Ok(json!({
                "success": false,
                "error": error.message(),
                "error_code": code.unwrap_or("terminal_service_unavailable"),
            }))
        }
    }
}

async fn mark_loop_complete(
    pool: Arc<Pool>,
    ctx: ToolContext,
    args: SessionArgs,
) -> Result<Value, ToolError> {
    let session_id = match target(&pool, &ctx, &args.session_id).await? {
        Ok(id) => id,
        Err(error) => {
            return Ok(json!({"success": false, "error": error, "session_id": args.session_id}));
        }
    };
    let update = pool
        .transaction(None, async |tx| {
            mutate_in(tx, session_id, &["stop_reason"], false, |variables| {
                variables.insert("stop_reason".into(), json!("completed"));
                ((), true)
            })
            .await
        })
        .await;
    if let Err(error) = update {
        return Ok(json!({
            "success": false,
            "error": format!("Failed to set stop_reason: {error}"),
            "session_id": session_id,
        }));
    }
    Ok(json!({
        "success": true,
        "session_id": session_id,
        "stop_reason": "completed",
        "message": "Autonomous loop marked complete - session will not chain",
    }))
}

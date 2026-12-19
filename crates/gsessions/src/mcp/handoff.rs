//! The native `gobby-sessions` handoff tools, ported from Python's
//! `mcp_proxy/tools/sessions/_handoff.py` and `_terminal.py`.

use std::sync::Arc;

use gobby_core::mcp::{ToolContext, ToolDefinition, ToolError};
use gobby_core::postgres_pool::Pool;
use schemars::{JsonSchema, Schema};
use serde::Deserialize;
use serde_json::{Value, json};

use super::writes::{plain_types, resolved_caller};
use super::{Transcripts, failed};
use crate::handoff_read::{self, HandoffRead};
use crate::handoff_stage::{self, FOUND_WORK_DISPOSITIONS};
use crate::ports::UnboundHandoffHost;

const GET_HANDOFF: &str = "With no arguments, consume the current session's pending compact handoff. With agent_run_id, idempotently read that child run's final agent_end handoff as its parent session. With failed_attempt_id, explicitly read the caller's failed undelivered handoff without delivery or receipt. Set reconcile_late_compact=true with failed_attempt_id to deliver only after a matching, timely provider compact notification.";
const SET_HANDOFF: &str = "Store a structured handoff and compact the current session in place.";
const FOUND_WORK: &str = "Findings this epoch placed on the found-work ladder. Each entry names the finding, its disposition, and the ref that proves it: 'fixed' with the #N task this session or a spawned descendant claimed or closed; 'escalated' with the active owner session ref after send_message; 'filed-task' with the #N rung-3 task this session created carrying needs-decision, needs-planning, or clean-window. A finding without a disposition belongs in the ladder, not the handoff. Entries render under Notes; a consumed handoff with an entry not marked fixed arms the continuing session's found-work gate.";

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = plain_types)]
struct GetHandoffArgs {
    #[serde(default)]
    agent_run_id: Option<String>,
    #[serde(default)]
    failed_attempt_id: Option<String>,
    #[serde(default)]
    reconcile_late_compact: bool,
}

/// The payload as given. `set_handoff` answers a malformed field with its own refusal.
#[derive(Deserialize, JsonSchema)]
#[schemars(transform = published_schema)]
struct SetHandoffArgs(Value);

fn published_schema(schema: &mut Schema) {
    let text = json!({"type": "string", "minLength": 1});
    let list = json!({"type": "array", "items": text, "default": []});
    let published = json!({
        "type": "object",
        "properties": {
            "current_state": text,
            "next_steps": {"type": "array", "minItems": 1, "items": text},
            "what_was_accomplished": list,
            "key_decisions": list,
            "problems_encountered": list,
            "what_didnt_work": list,
            "blockers": list,
            "notes": list,
            "references": list,
            "found_work": {
                "type": "array",
                "default": [],
                "description": FOUND_WORK,
                "items": {
                    "type": "object",
                    "properties": {
                        "finding": text,
                        "disposition": {"type": "string", "enum": FOUND_WORK_DISPOSITIONS},
                        "ref": text,
                    },
                    "required": ["finding", "disposition", "ref"],
                    "additionalProperties": false,
                },
            },
        },
        "required": ["current_state", "next_steps"],
        "additionalProperties": false,
    });
    if let Value::Object(published) = published {
        *schema = published.into();
    }
}

pub(super) fn tools(transcripts: &Transcripts) -> [ToolDefinition; 2] {
    let (read, stage_pool) = (transcripts.clone(), Arc::clone(&transcripts.pool));
    [
        ToolDefinition::new("get_handoff", GET_HANDOFF, move |ctx, args| {
            get_handoff(read.clone(), ctx, args)
        }),
        ToolDefinition::new("set_handoff", SET_HANDOFF, move |ctx, args| {
            set_handoff(Arc::clone(&stage_pool), ctx, args)
        }),
    ]
}

async fn get_handoff(
    transcripts: Transcripts,
    ctx: ToolContext,
    args: GetHandoffArgs,
) -> Result<Value, ToolError> {
    let pool = &transcripts.pool;
    let caller = resolved_caller(pool, &ctx).await?;
    let hub = transcripts
        .host()
        .and_then(|(host, config)| host.hub_transcripts(config.as_ref()));
    let selection = HandoffRead {
        agent_run_id: args.agent_run_id.as_deref(),
        failed_attempt_id: args.failed_attempt_id.as_deref(),
        reconcile_late_compact: args.reconcile_late_compact,
    };
    handoff_read::get_handoff(pool, caller, selection, None, hub.as_ref())
        .await
        .map_err(|error| failed(error.message()))
}

async fn set_handoff(
    pool: Arc<Pool>,
    ctx: ToolContext,
    SetHandoffArgs(payload): SetHandoffArgs,
) -> Result<Value, ToolError> {
    let caller = resolved_caller(&pool, &ctx).await?;
    handoff_stage::set_handoff(&pool, caller, payload, &UnboundHandoffHost)
        .await
        .map_err(|error| failed(error.message()))
}

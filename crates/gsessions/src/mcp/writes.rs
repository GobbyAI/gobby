//! The native `gobby-sessions` write tools, ported from Python's
//! `mcp_proxy/tools/sessions/_registration.py` and `_status_line.py`.

use std::sync::Arc;

use gobby_core::machine::read_machine_id_from_home;
use gobby_core::mcp::{ToolContext, ToolDefinition, ToolError};
use gobby_core::postgres_pool::{Pool, TransactionError};
use schemars::{JsonSchema, Schema};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::failed;
use crate::claim_hold;
use crate::events::StatusEffects;
use crate::family::SESSIONS;
use crate::feedback;
use crate::http::mutations::resolve;
use crate::model::{SessionRow, session_ref};
use crate::mutate::{StatusSink, python_error_text};
use crate::ports::{SessionTerminalsPort, TerminalBinding, UnboundTerminals};
use crate::refs::python_uuid;
use crate::register::{
    MissingTranscript, RegisterError, Registration, machine_ownership_envelope, register_in,
    revive_registered,
};
use crate::status_line::{self, TranscriptFlusher};
use crate::store::session_row;

const REGISTER_SESSION: &str =
    "Register a session with Gobby. For hookless clients (Agent SDK, etc.)
that don't trigger SessionStart hooks.

Idempotent: calling with the same external_id + source + project_id
returns the existing session instead of creating a duplicate.

machine_id and project_id are auto-resolved from the local environment if omitted.";
const SET_STATUS_LINE: &str = "Set or clear the one-line status this session shows about its current work. The override lasts until the next nonblank assistant text. Pass null or a blank line to clear it. At most 120 characters. Only the calling session's own line can be set.";

const HOLD_SESSION_CLAIMS: &str = "Root terminal operators only: keep a parked seat's task claims through its absence (e.g. a directed CLI update) until release, proven resume, or the revival horizon. Returns the fixed expiry. Only the placing session may renew a live hold.";
const RELEASE_SESSION_CLAIMS_HOLD: &str = "Root terminal operators only: release a seat's claim hold. Only the placing session may release a live hold.";
const FEEDBACK: &str = "Store zero or more structured Gobby feedback observations atomically.";

/// Python records an optional argument as its plain type, so its proxy refuses an explicit
/// null, and an integer carries no format.
pub(super) fn plain_types(schema: &mut Schema) {
    let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut) else {
        return;
    };
    for property in properties.values_mut().filter_map(Value::as_object_mut) {
        property.remove("format");
        if property.get("default").is_some_and(Value::is_null) {
            property.remove("default");
        }
        let plain = match property.get("type") {
            Some(Value::Array(types)) => types.iter().find(|name| *name != "null").cloned(),
            _ => None,
        };
        if let Some(plain) = plain {
            property.insert("type".into(), plain);
        }
    }
}

#[derive(Deserialize, JsonSchema)]
#[schemars(transform = plain_types)]
struct RegisterSessionArgs {
    external_id: String,
    source: String,
    #[serde(default)]
    machine_id: Option<String>,
    #[serde(default)]
    project_id: Option<String>,
    #[serde(default)]
    git_branch: Option<String>,
    #[serde(default)]
    parent_session_id: Option<String>,
    #[serde(default)]
    agent_depth: i32,
    #[serde(default)]
    sandbox_enabled: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
#[schemars(transform = plain_types)]
struct SetStatusLineArgs {
    status_line: String,
    #[serde(default)]
    session_id: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
struct HoldSessionClaimsArgs {
    session_id: String,
    reason: String,
}

#[derive(Deserialize, JsonSchema)]
struct ReleaseSessionClaimsHoldArgs {
    session_id: String,
}

#[derive(Deserialize, JsonSchema)]
#[schemars(transform = feedback::published_schema)]
struct FeedbackArgs {
    #[schemars(with = "Value")]
    observations: Vec<feedback::Observation>,
}

pub(super) fn tools(
    pool: &Arc<Pool>,
    flusher: &Arc<TranscriptFlusher>,
    terminals: Option<&SessionTerminalsPort>,
) -> Vec<ToolDefinition> {
    let (hold_pool, release_pool) = (Arc::clone(pool), Arc::clone(pool));
    let feedback_pool = Arc::clone(pool);
    let (register_pool, terminals) = (Arc::clone(pool), terminals.cloned());
    let (status_pool, flusher) = (Arc::clone(pool), Arc::clone(flusher));
    vec![
        ToolDefinition::new("register_session", REGISTER_SESSION, move |ctx, args| {
            register_session(Arc::clone(&register_pool), terminals.clone(), ctx, args)
        }),
        ToolDefinition::new("set_status_line", SET_STATUS_LINE, move |ctx, args| {
            set_status_line(Arc::clone(&status_pool), Arc::clone(&flusher), ctx, args)
        }),
        ToolDefinition::new(
            "hold_session_claims",
            HOLD_SESSION_CLAIMS,
            move |ctx: ToolContext, args: HoldSessionClaimsArgs| {
                let pool = Arc::clone(&hold_pool);
                async move {
                    let (target, reason) = (&args.session_id, &args.reason);
                    claim_hold::hold(&pool, caller_ref(&ctx), target, reason)
                        .await
                        .map_err(failed)
                }
            },
        ),
        ToolDefinition::new(
            "release_session_claims_hold",
            RELEASE_SESSION_CLAIMS_HOLD,
            move |ctx: ToolContext, args: ReleaseSessionClaimsHoldArgs| {
                let pool = Arc::clone(&release_pool);
                async move {
                    claim_hold::release(&pool, caller_ref(&ctx), &args.session_id)
                        .await
                        .map_err(failed)
                }
            },
        ),
        ToolDefinition::new("feedback", FEEDBACK, move |ctx, args| {
            submit_feedback(Arc::clone(&feedback_pool), ctx, args)
        }),
    ]
}

/// The tools are built before the family starts, so each call reads the started services.
/// Without them a write still commits and nothing is published.
fn sink() -> StatusSink {
    SESSIONS.services().map_or_else(
        || Arc::new(|_| {}) as StatusSink,
        |services| services.sink(),
    )
}

fn caller_ref(ctx: &ToolContext) -> Option<&str> {
    ctx.session_id
        .as_deref()
        .filter(|caller| !caller.is_empty())
}

/// This daemon's machine. Before the family starts only the gateway's verified machine is
/// known.
fn local_machine(ctx: &ToolContext) -> Option<String> {
    match SESSIONS.services() {
        Some(services) => read_machine_id_from_home(services.home()).ok(),
        None => ctx.machine_id.clone(),
    }
}

async fn load(
    pool: &Pool,
    reference: &str,
    project: Option<Uuid>,
) -> Result<Option<SessionRow>, TransactionError> {
    let Some(id) = resolve(pool, reference, project).await? else {
        return Ok(None);
    };
    pool.transaction(None, async |tx| -> Result<_, TransactionError> {
        session_row(tx, id).await
    })
    .await
}

fn register_failed(text: impl std::fmt::Display) -> Value {
    json!({"error": format!("Failed to register session: {text}")})
}

async fn register_session(
    pool: Arc<Pool>,
    bound: Option<SessionTerminalsPort>,
    ctx: ToolContext,
    args: RegisterSessionArgs,
) -> Result<Value, ToolError> {
    fn given(value: &Option<String>) -> Option<&str> {
        value.as_deref().filter(|value| !value.is_empty())
    }
    let Some(project) = given(&args.project_id).or(given(&ctx.project_id)) else {
        return Ok(json!({
            "error": "Could not determine project_id — run 'gobby init' or pass it explicitly"
        }));
    };
    let invalid =
        |value: &str| register_failed(format!("invalid input syntax for type uuid: \"{value}\""));
    let Some(project_id) = python_uuid(project) else {
        return Ok(invalid(project));
    };
    let caller = match given(&ctx.session_id) {
        None => None,
        Some(reference) => {
            let caller = load(&pool, reference, Some(project_id))
                .await
                .map_err(failed)?;
            let Some(caller) = caller else {
                return Ok(json!({
                    "error": "Current MCP session could not be resolved.",
                    "error_code": "ambient_session_not_found",
                }));
            };
            if caller.source == args.source
                && (caller.external_id != args.external_id || caller.project_id != project_id)
            {
                return Ok(json!({
                    "error": "Registration identity does not match the current MCP session.",
                    "error_code": "identity_mismatch",
                    "session_id": caller.id,
                    "session_ref": session_ref(&caller),
                    "canonical_external_id": caller.external_id,
                    "observed_external_id": args.external_id,
                }));
            }
            Some(caller.id)
        }
    };
    let Some(local) = local_machine(&ctx) else {
        return Ok(register_failed("the local machine ID is not available"));
    };
    // A caller may name only this machine. Python compares the texts, so another spelling of
    // the same ID is refused too.
    if let Some(machine) = given(&args.machine_id).filter(|machine| *machine != local) {
        return Ok(machine_ownership_envelope(
            &args.external_id,
            machine,
            &local,
        ));
    }
    let Some(machine_id) = python_uuid(&local) else {
        return Ok(invalid(&local));
    };
    let parent_session_id = match args.parent_session_id.as_deref() {
        None => None,
        Some(parent) => match python_uuid(parent) {
            Some(parent) => Some(parent),
            None => return Ok(invalid(parent)),
        },
    };
    let registration = Registration {
        external_id: &args.external_id,
        source: &args.source,
        machine_id,
        project_id,
        transcript_path: None,
        git_branch: args.git_branch.as_deref(),
        parent_session_id,
        agent_run_id: None,
        agent_depth: args.agent_depth,
        sandbox_enabled: args.sandbox_enabled,
        sandbox_policy_hash: None,
    };
    let registered = pool
        .transaction(None, async |tx| {
            register_in(tx, &registration, MissingTranscript::Keep).await
        })
        .await;
    let registered = match registered {
        Ok(registered) => registered,
        Err(error) => {
            if let Some(envelope) = error.ownership_envelope() {
                return Ok(envelope);
            }
            return Ok(match &error {
                RegisterError::MachineNotRegistered(_) => {
                    json!({"error": error.to_string(), "error_code": "machine_not_registered"})
                }
                RegisterError::Storage(storage) => register_failed(python_error_text(storage)),
                _ => register_failed(&error),
            });
        }
    };
    sink()(StatusEffects {
        session_id: registered.row.id,
        project_id: registered.row.project_id,
        event: registered.event,
        transition: None,
    });
    let unbound = UnboundTerminals::new(&pool);
    let terminals: &dyn TerminalBinding = match &bound {
        Some(port) => &*port.0,
        None => &unbound,
    };
    let session = match revive_registered(&pool, registered.row, caller, terminals, sink()).await {
        Ok(session) => session,
        Err(error) => return Ok(register_failed(python_error_text(&error))),
    };
    let mut result = json!({
        "session_id": session.id,
        "session_ref": session_ref(&session),
        "external_id": session.external_id,
        "status": session.status,
        "source": session.source,
        "project_id": session.project_id,
    });
    if args.source == "codex" {
        // The repair of a lost binding belongs to the terminal owner, so no seat is
        // verified here.
        result["terminal_binding"] = if caller == Some(session.id) {
            json!({
                "status": "unbound",
                "reason": "No unique verified native seat; operator terminal registration is required.",
                "terminal_id": null,
            })
        } else {
            json!({
                "status": "unbound",
                "reason": "Repair requires the current MCP session.",
            })
        };
    }
    Ok(result)
}

/// The calling session. Python resolves it without a project, so a bare `#N` names nobody.
pub(super) async fn resolved_caller(
    pool: &Pool,
    ctx: &ToolContext,
) -> Result<Option<Uuid>, ToolError> {
    match caller_ref(ctx) {
        Some(reference) => resolve(pool, reference, None).await.map_err(failed),
        None => Ok(None),
    }
}

async fn submit_feedback(
    pool: Arc<Pool>,
    ctx: ToolContext,
    args: FeedbackArgs,
) -> Result<Value, ToolError> {
    let Some(caller) = resolved_caller(&pool, &ctx).await? else {
        return Ok(json!({"success": false, "error": "No session context available"}));
    };
    feedback::submit(&pool, caller, args.observations)
        .await
        .map_err(|error| failed(error.message()))
}

async fn set_status_line(
    pool: Arc<Pool>,
    flusher: Arc<TranscriptFlusher>,
    ctx: ToolContext,
    args: SetStatusLineArgs,
) -> Result<Value, ToolError> {
    let caller = resolved_caller(&pool, &ctx).await?;
    status_line::set_status_line(
        &pool,
        caller,
        args.session_id.as_deref(),
        Some(args.status_line.as_str()),
        Some(&*flusher),
        sink(),
    )
    .await
    .map_err(|error| failed(error.message()))
}

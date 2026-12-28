//! Stages an authored handoff and starts its compact, ported from Python's `set_handoff` in
//! `mcp_proxy/tools/sessions/_terminal.py`, with the ports its owners supply.

use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_core::session_variables::{SessionVariableError, mutate_in};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::feedback::{Invalid, Proof, check_disposition};
use crate::handoff_read::markers;
use crate::handoff_reconcile::is_legacy_enter_failure;
use crate::handoff_records::{
    FoundWork, HandoffError, HandoffPayload, insert_compact_receipt, nonblank,
};
use crate::handoff_state::{
    FAILED, GATE, PENDING, Variables, names_attempt, restore_staged_handoff, stage, text,
};
use crate::http::truthy;
use crate::variables::string_repr;

pub(crate) const FOUND_WORK_DISPOSITIONS: [&str; 3] = ["fixed", "escalated", "filed-task"];
const WORKSPACE_DIR: &str = "_agent_workspace_dir";
const GROK_CONTEXT: [&str; 2] = ["grok_pending_briefing", "grok_pending_turn_context"];
const GROK_DELIVERY: &str = "grok_pending_delivery";

pub struct HandoffTerminal {
    pub backend: String,
    pub target: String,
    pub live: bool,
}

pub struct WebChatHandoff {
    pub target: Uuid,
    pub queued: bool,
}

pub trait HandoffStageHost: Send + Sync {
    fn terminal_target(&self, session_id: Uuid) -> BoxFut<'_, Result<HandoffTerminal, String>>;

    /// The native owner has a qualified compact observer for this live AGY seat.
    fn supports_agy_compact(&self, _session_id: Uuid, _terminal: &HandoffTerminal) -> bool {
        false
    }

    fn interrupt_observer_error(&self, session_id: Uuid, source: &str) -> Option<String>;

    /// Reconcile an expired session. A refusal is the activity error returned to the caller.
    fn revive_expired(&self, session_id: Uuid) -> BoxFut<'_, Result<(), Value>>;

    fn staging_closed(&self, machine_id: Uuid) -> bool;

    /// None means the in-process registry is unavailable.
    fn web_chat_target(&self, session_id: Uuid) -> Option<WebChatHandoff>;

    fn dispatch_web_chat<'a>(
        &'a self,
        target: Uuid,
        session_id: Uuid,
        attempt_id: &'a str,
        handoff_id: Uuid,
    ) -> BoxFut<'a, Result<Value, String>>;
}

/// Stages the payload and answers Python's tool result, refusals included. A terminal compact
/// is only staged here, and a web chat compact is dispatched before the answer.
pub async fn set_handoff(
    pool: &Pool,
    caller: Option<Uuid>,
    payload: Value,
    host: &dyn HandoffStageHost,
) -> Result<Value, DomainError> {
    let Some(session_id) = caller else {
        return Ok(json!({
            "success": false,
            "error": "set_handoff requires current MCP SessionContext",
            "error_code": "session_context_required",
        }));
    };
    let (variables, source) = markers(pool, session_id).await?;
    if let Some(attempt_id) = unconfirmed_attempt(&variables, &source) {
        return Ok(json!({
            "success": false,
            "compacted": false,
            "handoff_staged": false,
            "delivery_unconfirmed": true,
            "attempt_id": attempt_id,
            "error_code": "compact_unconfirmed",
            "reason": "Call gobby-sessions:get_handoff to settle the unconfirmed compact first",
        }));
    }
    let session = pool
        .transaction(None, async |tx| -> Result<_, TransactionError> {
            tx.query_opt(
                "SELECT session_type, status FROM sessions WHERE id = $1",
                &[&session_id],
            )
            .await
        })
        .await
        .map_err(DomainError::internal)?;
    let Some(session) = session else {
        return Ok(json!({
            "success": false,
            "error": format!("Session {session_id} not found: Session '{session_id}' not found"),
            "error_code": "session_not_found",
        }));
    };
    let handoff = match authored(pool, session_id, &variables, payload).await {
        Ok(handoff) => handoff,
        Err(Invalid::Refused(error)) => {
            return Ok(json!({
                "success": false,
                "error": error,
                "error_code": "invalid_handoff",
            }));
        }
        Err(Invalid::Failed(error)) => return Err(error),
    };
    let session_type: String = session.get(0);
    let status: Option<String> = session.get(1);
    match session_type.as_str() {
        "web_chat" => compact_web_chat(pool, session_id, &handoff, host).await,
        "terminal" => {
            let status = status.as_deref();
            stage_terminal(pool, session_id, &source, status, &handoff, host).await
        }
        other => Ok(not_compacted(
            "unsupported_session_type",
            &format!("unsupported session_type: {other}"),
        )),
    }
}

fn not_compacted(code: &str, reason: &str) -> Value {
    json!({"compacted": false, "reason": reason, "error_code": code})
}

/// The attempt whose compact may still land, which a new one must not race.
fn unconfirmed_attempt<'v>(variables: &'v Variables, source: &str) -> Option<&'v str> {
    let gate = variables.get(GATE)?;
    let attempt_id = text(Some(gate), "attempt_id")?;
    let is_true = |name: &str| gate.get(name) == Some(&Value::Bool(true));
    let unconfirmed = text(Some(gate), "error_code") == Some("compact_unconfirmed")
        || is_legacy_enter_failure(gate, source);
    let unsettled = is_true("readiness_unconfirmed")
        || (names_attempt(variables.get(FAILED), attempt_id) && !variables.contains_key(PENDING));
    (is_true("delivery_failed") && unconfirmed && unsettled).then_some(attempt_id)
}

/// The normalized payload. The found-work ladder is checked before the other fields.
async fn authored(
    pool: &Pool,
    session_id: Uuid,
    variables: &Variables,
    mut payload: Value,
) -> Result<HandoffPayload, Invalid> {
    let entries = match payload.get("found_work") {
        Some(Value::Array(entries)) => entries.as_slice(),
        _ => &[],
    };
    let mut found_work = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let field = format!("found_work[{index}]");
        if !entry.is_object() {
            return Err(format!("{field} must be an object").into());
        }
        let finding = nonblank(entry.get("finding"), &format!("{field}.finding"))?;
        let disposition = text(Some(entry), "disposition")
            .filter(|disposition| FOUND_WORK_DISPOSITIONS.contains(disposition))
            .ok_or_else(|| {
                format!(
                    "{field}.disposition must be one of {}: a finding without a ladder \
                     disposition belongs in the ladder, not the handoff",
                    FOUND_WORK_DISPOSITIONS.join(", ")
                )
            })?;
        let reference = nonblank(entry.get("ref"), &format!("{field}.ref"))?;
        let proof = Proof::as_ref(&reference);
        check_disposition(pool, session_id, &field, disposition, proof).await?;
        found_work.push(FoundWork {
            finding,
            disposition: disposition.to_owned(),
            reference,
        });
    }
    if let Some(workspace) = variables
        .get(WORKSPACE_DIR)
        .and_then(Value::as_str)
        .filter(|workspace| !workspace.is_empty())
    {
        let reference = json!(format!("Agent workspace: {workspace}"));
        match payload.get_mut("references") {
            Some(Value::Array(references)) => references.push(reference),
            None | Some(Value::Null) => payload["references"] = json!([reference]),
            // Not a list, which `build` refuses.
            Some(_) => {}
        }
    }
    Ok(HandoffPayload::build(|name| payload.get(name), found_work)?)
}

async fn compact_web_chat(
    pool: &Pool,
    session_id: Uuid,
    handoff: &HandoffPayload,
    host: &dyn HandoffStageHost,
) -> Result<Value, DomainError> {
    let Some(chat) = host.web_chat_target(session_id) else {
        return Ok(not_compacted(
            "web_chat_registry_unavailable",
            "web_chat session registry is not available",
        ));
    };
    let attempt_id = Uuid::new_v4().simple().to_string();
    let closed = |machine_id| host.staging_closed(machine_id);
    let staged = stage(pool, session_id, &attempt_id, handoff, chat.queued, closed).await;
    let handoff_id = match staged {
        Ok(handoff_id) => handoff_id,
        Err(error) => return Ok(not_compacted("dispatch_failed", &error.to_string())),
    };
    let dispatched = host
        .dispatch_web_chat(chat.target, session_id, &attempt_id, handoff_id)
        .await;
    let mut result = match dispatched {
        Ok(result) if truthy(result.get("compacted")) => result,
        refused => {
            restore_staged_handoff(pool, session_id, &attempt_id, None).await?;
            return Ok(refused.unwrap_or_else(|reason| not_compacted("dispatch_failed", &reason)));
        }
    };
    if let Err(error) = clear_queued_context(pool, session_id).await {
        // Stale context is only noise for the continuing turn.
        tracing::debug!(%session_id, %error, "queued context was not cleared");
    }
    if !truthy(result.get("queued")) && !truthy(result.get("handoff_delivered")) {
        let recorded = pool
            .transaction(None, async |tx| -> Result<_, HandoffError> {
                insert_compact_receipt(tx, handoff_id, &attempt_id, session_id).await
            })
            .await;
        if let Err(error) = &recorded {
            let error_class = match error {
                HandoffError::Refused(_) => "refused",
                HandoffError::Storage(error) => error.log_class(),
            };
            tracing::warn!(%session_id, %attempt_id, error_class, "compact delivery was not recorded");
        }
        result["handoff_delivered"] = Value::Bool(recorded.is_ok());
    }
    result["attempt_id"] = json!(attempt_id);
    result["handoff_staged"] = Value::Bool(true);
    Ok(result)
}

/// Drops context queued for the epoch the compact ended.
async fn clear_queued_context(pool: &Pool, session_id: Uuid) -> Result<(), SessionVariableError> {
    pool.transaction(None, async |tx| {
        clear_queued_context_locked(tx, session_id).await
    })
    .await
}

pub(crate) async fn clear_queued_context_locked(
    tx: &gobby_core::postgres_pool::Transaction<'_>,
    session_id: Uuid,
) -> Result<(), SessionVariableError> {
    let keys = [GROK_CONTEXT[0], GROK_CONTEXT[1], GROK_DELIVERY];
    mutate_in(tx, session_id, &keys, false, |variables| {
        let mut changed = false;
        for name in GROK_CONTEXT {
            if has_component(variables.get(name)) {
                variables.insert(name.to_owned(), json!([]));
                changed = true;
            }
        }
        let delivery = variables.get(GROK_DELIVERY);
        if text(delivery, "envelope_id").is_some_and(|envelope| !envelope.is_empty())
            && has_component(delivery.and_then(|delivery| delivery.get("components")))
        {
            variables.insert(GROK_DELIVERY.to_owned(), Value::Null);
            changed = true;
        }
        ((), changed)
    })
    .await
}

/// Whether the list holds an entry a delivery could still send.
fn has_component(list: Option<&Value>) -> bool {
    let sendable = |item: &Value| {
        text(Some(item), "id").is_some()
            && text(Some(item), "text").is_some()
            && item.get("message_ids").is_none_or(|ids| {
                ids.as_array()
                    .is_some_and(|ids| ids.iter().all(Value::is_string))
            })
    };
    list.and_then(Value::as_array)
        .is_some_and(|items| items.iter().any(sendable))
}

async fn stage_terminal(
    pool: &Pool,
    session_id: Uuid,
    source: &str,
    status: Option<&str>,
    handoff: &HandoffPayload,
    host: &dyn HandoffStageHost,
) -> Result<Value, DomainError> {
    if status == Some("deleted") {
        let reason = format!("Session {session_id} is deleted");
        return Ok(not_compacted("session_deleted", &reason));
    }
    let command = match source {
        "agy" | "claude" | "codex" | "grok" => "/compact",
        "droid" => "/compress",
        _ => {
            let reason = format!(
                "no compaction command known for cli={}",
                string_repr(source)
            );
            return Ok(not_compacted("no_compaction_command", &reason));
        }
    };
    if let Some(provider) = headless_provider(pool, session_id)
        .await
        .map_err(DomainError::internal)?
    {
        let reason = format!(
            "This {provider} agent run is headless: the CLI reads nothing from its terminal, so \
             no compaction command can be delivered"
        );
        let mut refusal = not_compacted("headless_agent_run", &reason);
        refusal["retry_guidance"] = json!(
            "Do not call set_handoff again in this run. Continue the task with the remaining \
             context, keep tool results small, and finish with end_agent_run."
        );
        return Ok(refusal);
    }
    let terminal = match host.terminal_target(session_id).await {
        Ok(terminal) => terminal,
        Err(reason) => return Ok(not_compacted("terminal_target_unavailable", &reason)),
    };
    if !terminal.live {
        let reason = format!(
            "{} target {} is not live",
            terminal.backend, terminal.target
        );
        return Ok(not_compacted("terminal_target_not_live", &reason));
    }
    if source == "agy" && !host.supports_agy_compact(session_id, &terminal) {
        return Ok(not_compacted(
            "agy_compact_unavailable",
            "No qualified native compact observer is available for this AGY terminal",
        ));
    }
    let staged = |attempt_id: &str| {
        json!({
            "success": true,
            "handoff_staged": true,
            "delivery_pending": true,
            "attempt_id": attempt_id,
            "session_id": session_id,
            "clear_session": false,
            "command": command,
            "cli": source,
            "via": terminal.backend,
        })
    };
    // A second attempt would race the first for one compact boundary, so the attempt in
    // flight keeps the handoff it staged.
    if let Some(attempt_id) = pending_attempt(pool, session_id)
        .await
        .map_err(DomainError::internal)?
    {
        let mut answer = staged(&attempt_id);
        answer["reused_attempt"] = Value::Bool(true);
        return Ok(answer);
    }
    if status == Some("expired")
        && let Err(refusal) = host.revive_expired(session_id).await
    {
        let part = |name: &str| text(Some(&refusal), name).unwrap_or_default();
        let mut answer = json!({
            "compacted": false,
            "reason": format!("{}: {}", part("error_code"), part("error")),
        });
        if let (Some(answer), Value::Object(refusal)) = (answer.as_object_mut(), refusal) {
            answer.extend(refusal);
        }
        return Ok(answer);
    }
    if let Some(reason) = host.interrupt_observer_error(session_id, source) {
        let mut refusal = not_compacted("interrupt_observation_unavailable", &reason);
        refusal["continuation_pending"] = Value::Bool(false);
        return Ok(refusal);
    }
    let attempt_id = Uuid::new_v4().simple().to_string();
    let closed = |machine_id| host.staging_closed(machine_id);
    match stage(pool, session_id, &attempt_id, handoff, true, closed).await {
        Ok(_) => Ok(staged(&attempt_id)),
        Err(error) => Ok(not_compacted(
            "staging_failed",
            &format!("failed to stage handoff: {error}"),
        )),
    }
}

/// The provider of the session's active agent run when its CLI reads nothing from its
/// terminal.
pub async fn headless_provider(
    pool: &Pool,
    session_id: Uuid,
) -> Result<Option<String>, TransactionError> {
    let run = pool
        .transaction(None, async |tx| -> Result<_, TransactionError> {
            tx.query_opt(
                "SELECT provider, resume_metadata_json ->> 'provider_cli_mode' FROM agent_runs
                 WHERE child_session_id = $1 AND status IN ('queued', 'running', 'pending')
                 ORDER BY created_at DESC LIMIT 1",
                &[&session_id],
            )
            .await
        })
        .await?;
    Ok(run.and_then(|run| {
        let provider: String = run.get(0);
        let mode: Option<String> = run.get(1);
        let headless = match provider.as_str() {
            "droid" => true,
            "agy" | "grok" => mode.as_deref() != Some("terminal"),
            _ => false,
        };
        headless.then_some(provider)
    }))
}

/// The staged attempt whose compact boundary is not recorded yet.
async fn pending_attempt(
    pool: &Pool,
    session_id: Uuid,
) -> Result<Option<String>, TransactionError> {
    let row = pool
        .transaction(None, async |tx| -> Result<_, TransactionError> {
            tx.query_opt(
                "SELECT marker ->> 'attempt_id'
                 FROM (SELECT variables -> $2::text AS marker FROM session_variables
                       WHERE session_id = $1) pending
                 WHERE marker -> 'clear_session' = 'false'::jsonb
                   AND jsonb_typeof(marker -> 'attempt_id') = 'string'
                   AND marker ->> 'attempt_id' <> ''
                   AND jsonb_typeof(marker -> 'handoff_record_id') = 'string'
                   AND NOT EXISTS (SELECT 1 FROM session_handoff_deliveries d
                                   WHERE d.handoff_id::text = marker ->> 'handoff_record_id')",
                &[&session_id, &PENDING],
            )
            .await
        })
        .await?;
    Ok(row.map(|row| row.get(0)))
}

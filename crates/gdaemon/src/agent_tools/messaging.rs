use std::borrow::Cow;
use std::sync::Arc;

use gobby_agents::messaging::admission::{MessagingService, SENDER_MISMATCH, SendMessage};
use gobby_agents::messaging::attachments::get_for_caller;
use gobby_agents::messaging::mailbox::{HistoryDirection, HistoryQuery, Mailbox, WakeDispatcher};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::hub_identity::system_session_id;
use gobby_core::mcp::{ToolCaller, ToolContext, ToolDefinition};
use gobby_core::postgres_pool::{FenceCapture, Pool};
use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::attachment_facts::{MailboxFacts, resolve_session, sender};
use super::attachments::{
    TargetKind, message_payload, parse_id, project_scope, publish_messages, send_result, target,
    write_parent_result,
};
use crate::websocket::broker::BroadcastBroker;

#[derive(Deserialize)]
struct SendArgs {
    target: Option<String>,
    #[serde(default)]
    content: String,
    target_id: Option<String>,
    from_session: Option<String>,
    project_id: Option<String>,
    #[serde(default = "normal_priority")]
    priority: String,
    wake: Option<bool>,
    #[serde(default = "message_type")]
    message_type: String,
    metadata: Option<Map<String, Value>>,
    #[serde(default = "brief")]
    brief: bool,
}

impl JsonSchema for SendArgs {
    fn schema_name() -> Cow<'static, str> {
        "SendMessage".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "object", "required": [],
            "properties": {
                "target": {"type": "string", "enum": ["global", "project", "parent", "session", "agent"]},
                "content": {"type": "string", "default": ""},
                "target_id": {"type": "string"},
                "from_session": {"type": "string"},
                "project_id": {"type": "string"},
                "priority": {"type": "string", "default": "normal"},
                "wake": {"type": "boolean"},
                "message_type": {"type": "string", "default": "message"},
                "metadata": {"type": "object"},
                "brief": {"type": "boolean", "default": true}
            },
        })
    }
}

fn normal_priority() -> String {
    "normal".into()
}

fn message_type() -> String {
    "message".into()
}

fn brief() -> bool {
    true
}

#[derive(Deserialize, JsonSchema)]
struct MessageArgs {
    message_id: String,
}

#[derive(Deserialize)]
struct HistoryArgs {
    target_session_id: String,
    #[serde(default = "all_directions")]
    direction: String,
    #[serde(default)]
    undelivered_only: bool,
    message_type: Option<String>,
    #[serde(default = "history_limit")]
    limit: u64,
    #[serde(default)]
    offset: u64,
}

impl JsonSchema for HistoryArgs {
    fn schema_name() -> Cow<'static, str> {
        "InterSessionMessageHistory".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "object", "required": ["target_session_id"],
            "properties": {
                "target_session_id": {"type": "string"},
                "direction": {"type": "string", "default": "all"},
                "undelivered_only": {"type": "boolean", "default": false},
                "message_type": {"type": "string"},
                "limit": {"type": "integer", "default": 50},
                "offset": {"type": "integer", "default": 0}
            },
        })
    }
}

fn all_directions() -> String {
    "all".into()
}

fn history_limit() -> u64 {
    50
}

pub(super) fn tools(
    pool: Arc<Pool>,
    wakes: Arc<dyn WakeDispatcher>,
    broker: Option<BroadcastBroker>,
) -> [ToolDefinition; 3] {
    // Live wake decisions, including web-chat, remain with the worker dispatcher.
    let mailbox = Arc::new(Mailbox::new(pool.clone(), wakes));
    let send_pool = pool.clone();
    let send_mailbox = mailbox.clone();
    let message_pool = pool.clone();
    let message_mailbox = mailbox.clone();
    [
        ToolDefinition::new(
            "send_message",
            "Send a durable message to a session, parent, agent run, project, or all live sessions \
             on this machine. A spawned agent can omit the target to send to its parent. Direct \
             and global sends request a wake by default. Project broadcasts request a wake only \
             with wake=true. Pass brief=false for selector, message, and wake details.",
            move |context, args: SendArgs| {
                let pool = send_pool.clone();
                let mailbox = send_mailbox.clone();
                let broker = broker.clone();
                async move {
                    let fence =
                        FenceCapture::current_for(&pool).unwrap_or_else(|| pool.capture_fence());
                    Ok(fence
                        .scope(send_message(pool, mailbox, broker.as_ref(), context, args))
                        .await)
                }
            },
        ),
        ToolDefinition::new(
            "get_inter_session_message",
            "Retrieve one complete stored inter-session message by ID. The calling session must \
             be the sender or recipient.",
            move |context, args: MessageArgs| {
                let pool = message_pool.clone();
                let mailbox = message_mailbox.clone();
                async move { Ok(get_message(&pool, &mailbox, &context, &args.message_id).await) }
            },
        )
        .read_only(true),
        ToolDefinition::new(
            "get_inter_session_messages",
            "Read-only query of inter-session message history. Returns sent and/or received \
             messages without marking them as delivered. Use for debugging, audit, and visibility.",
            move |context, args: HistoryArgs| {
                let pool = pool.clone();
                let mailbox = mailbox.clone();
                async move { Ok(get_history(&pool, &mailbox, &context, args).await) }
            },
        )
        .read_only(true),
    ]
}

async fn send_message(
    pool: Arc<Pool>,
    mailbox: Arc<Mailbox>,
    broker: Option<&BroadcastBroker>,
    context: ToolContext,
    args: SendArgs,
) -> Value {
    let Some(reference) = args
        .from_session
        .as_deref()
        .or(context.session_id.as_deref())
    else {
        return error("from_session is required and no SessionContext session_id is available");
    };
    if args.content.trim().is_empty() {
        return error("content is required.");
    }
    let Some(caller) = context.caller else {
        return refusal(
            "missing_session_context",
            "A verified caller is required to send a message.",
        );
    };
    let client = match pool.get().await {
        Ok(client) => client,
        Err(_) => return error(super::HUB_UNAVAILABLE),
    };
    let project = context.project_id.as_deref().and_then(parse_id);
    let from = match resolve_session(&client, reference, project).await {
        Ok(from) => from,
        Err(problem) => return send_error(&problem),
    };
    if matches!(
        caller,
        ToolCaller::ApiKey { .. } | ToolCaller::Browser { .. }
    ) {
        let own = match context.session_id.as_deref() {
            Some(session) => resolve_session(&client, session, project).await.ok(),
            None => None,
        };
        if own != Some(from) {
            return refusal(
                SENDER_MISMATCH,
                "Sessions can send messages only as their own session.",
            );
        }
    }
    let from_seat = match sender(&client, from).await {
        Ok(seat) => seat,
        Err(problem) => return send_error(&problem),
    };
    let kind = match args
        .target
        .as_deref()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "global" => TargetKind::Global,
        "project" => TargetKind::Project,
        "parent" => TargetKind::Parent,
        "session" => TargetKind::Session,
        "agent" => TargetKind::Agent,
        "" if from_seat.spawned => TargetKind::Parent,
        "" => {
            return refusal(
                "target_required",
                "target is required unless the caller is a spawned agent.",
            );
        }
        _ => return refusal("invalid_message_target", "Unknown message target."),
    };
    let target = match target(kind, args.target_id.as_deref()) {
        Ok(target) => target,
        Err(problem) => return problem,
    };
    let implicit_project = if matches!(kind, TargetKind::Agent) {
        context.project_id.as_deref()
    } else {
        None
    };
    let project = match project_scope(
        &client,
        kind,
        args.project_id.as_deref(),
        implicit_project,
        from == system_session_id(from_seat.machine),
    )
    .await
    {
        Ok(project) => project,
        Err(problem) => return problem,
    };
    drop(client);

    let service = MessagingService::new(
        mailbox.clone(),
        Arc::new(MailboxFacts(pool.clone())),
        from_seat.machine,
    );
    let request = SendMessage {
        caller,
        from_session: from,
        target,
        content: args.content.clone(),
        wake: args.wake,
        priority: args.priority,
        message_type: args.message_type,
        metadata: args.metadata,
        project_id: project,
    };
    let result = match service.send_preserving_content(request).await {
        Ok(result) if result.error_code == Some(SENDER_MISMATCH) => {
            return refusal(
                SENDER_MISMATCH,
                result
                    .error
                    .as_deref()
                    .unwrap_or("Sender session mismatch."),
            );
        }
        Ok(result) => result,
        Err(problem) => return send_error(&problem),
    };
    if let [recipient] = result.recipient_session_ids.as_slice()
        && (matches!(kind, TargetKind::Parent) || from_seat.parent == Some(*recipient))
    {
        write_parent_result(&pool, from, &args.content).await;
    }
    let failed_broadcasts = publish_messages(broker, from, &result.recipient_session_ids);
    send_result(&mailbox, result, args.brief, None, failed_broadcasts).await
}

async fn get_message(pool: &Pool, mailbox: &Mailbox, context: &ToolContext, id: &str) -> Value {
    let Some(reference) = context.session_id.as_deref().filter(|id| !id.is_empty()) else {
        return refusal(
            "missing_session_context",
            "No calling session is available for message retrieval.",
        );
    };
    let session = match resolve_reference(pool, context, reference).await {
        Ok(session) => session,
        Err(problem) => return error(problem.message()),
    };
    let denied = || {
        refusal(
            "message_access_denied",
            "Only the message sender or recipient may retrieve it.",
        )
    };
    match &context.caller {
        None => return denied(),
        Some(ToolCaller::Session { session_id, .. } | ToolCaller::Agent { session_id, .. })
            if parse_id(session_id) != Some(session) =>
        {
            return denied();
        }
        _ => {}
    }
    let not_found = || {
        refusal(
            "message_not_found",
            &format!("Inter-session message not found: {id}"),
        )
    };
    let Some(id) = parse_id(id) else {
        return not_found();
    };
    let message = match mailbox.get(id).await {
        Ok(Some(message)) => message,
        Ok(None) => return not_found(),
        Err(problem) => return error(problem.message()),
    };
    if session != message.from_session && session != message.to_session {
        return denied();
    }
    let mut payload = match message_payload(&message) {
        Ok(payload) => payload,
        Err(_) => return error("Could not encode message metadata."),
    };
    let mut has_signoff = false;
    if let Some(Value::Object(metadata)) = message.metadata.filter(truthy) {
        for key in ["run_id", "task_id", "completion_id", "signoff_message"] {
            if let Some(value) = metadata.get(key).filter(|value| truthy(value)) {
                payload[key] = value.clone();
            }
        }
        has_signoff = ["signoff_message", "signoff"]
            .iter()
            .any(|key| metadata.get(*key).is_some_and(truthy));
        payload["metadata"] = Value::Object(metadata);
    }
    payload["has_signoff"] = json!(has_signoff);
    let mut result = json!({"success": true, "message": payload});
    match get_for_caller(pool, id, session).await {
        Ok(Some(attachment)) => result["attachment"] = attachment.summary(),
        Ok(None) => {}
        Err(problem) => return error(problem.message()),
    }
    result
}

async fn get_history(
    pool: &Pool,
    mailbox: &Mailbox,
    context: &ToolContext,
    args: HistoryArgs,
) -> Value {
    let direction = match HistoryDirection::parse(&args.direction) {
        Ok(direction) => direction,
        Err(problem) => return refusal("invalid_direction", problem.message()),
    };
    let session = match resolve_reference(pool, context, &args.target_session_id).await {
        Ok(session) => session,
        Err(problem) => return error(problem.message()),
    };
    let query = HistoryQuery {
        direction,
        undelivered_only: args.undelivered_only,
        message_type: args.message_type.as_deref(),
        limit: args.limit,
        offset: args.offset,
    };
    match mailbox.history(session, query).await {
        Ok(messages) => {
            let count = messages.len();
            let messages: Vec<_> = messages.into_iter().map(|message| json!({
                "id": message.id, "from_session": message.from_session, "to_session": message.to_session,
                "content": message.content, "priority": message.priority, "message_type": message.message_type,
                "sent_at": message.sent_at.to_rfc3339(),
            })).collect();
            json!({"success": true, "messages": messages, "count": count})
        }
        Err(problem) => error(problem.message()),
    }
}

async fn resolve_reference(
    pool: &Pool,
    context: &ToolContext,
    reference: &str,
) -> Result<uuid::Uuid, DomainError> {
    let project = context.project_id.as_deref().and_then(parse_id);
    let client = pool.get().await.map_err(DomainError::internal)?;
    resolve_session(&client, reference, project).await
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|number| number != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    }
}

fn send_error(problem: &DomainError) -> Value {
    if problem.class() == DomainErrorClass::Validation {
        refusal("invalid_message_target", problem.message())
    } else {
        error(problem.message())
    }
}

fn refusal(code: &str, message: &str) -> Value {
    json!({"success": false, "error_code": code, "error": message})
}

fn error(message: &str) -> Value {
    json!({"success": false, "error": message})
}

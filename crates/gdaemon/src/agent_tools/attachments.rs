use std::collections::BTreeMap;
use std::sync::Arc;

use gobby_agents::messaging::admission::{
    MessagingService, SENDER_MISMATCH, SendMessage, SendResult, Target,
};
use gobby_agents::messaging::attachments::{AttachmentDraft, get_for_caller};
use gobby_agents::messaging::mailbox::{Mailbox, Message, WakeDispatcher};
use gobby_core::hub_identity::system_session_id;
use gobby_core::json::{DumpError, Json, RAW_CANONICAL, dumps};
use gobby_core::mcp::{ToolCaller, ToolContext, ToolDefinition};
use gobby_core::postgres_pool::Pool;
use gobby_core::session_ref::python_uuid;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

const NOT_FOUND: &str = "No attachment for that message ID is readable by this session.";
const NOT_LIVE: &str = "The recipient session is not live. The message is stored and waits until that session resumes; no live wake was delivered.";

use super::attachment_facts::{MailboxFacts, resolve_session, sender};
use crate::websocket::broker::{Batch, BroadcastBroker};

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum TargetKind {
    Global,
    Project,
    Parent,
    Session,
    Agent,
}

impl TargetKind {
    fn name(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Project => "project",
            Self::Parent => "parent",
            Self::Session => "session",
            Self::Agent => "agent",
        }
    }
}

#[derive(Deserialize)]
struct SendAttachment {
    target: Option<TargetKind>,
    #[serde(default)]
    content: String,
    #[serde(default)]
    filename: String,
    #[serde(default)]
    document: String,
    #[serde(default = "markdown")]
    media_type: String,
    target_id: Option<String>,
    from_session: Option<String>,
    project_id: Option<String>,
    #[serde(default = "normal_priority")]
    priority: String,
    wake: Option<bool>,
    #[serde(default = "message_type")]
    message_type: String,
    metadata: Option<BTreeMap<String, Value>>,
    #[serde(default = "yes")]
    brief: bool,
}

fn markdown() -> String {
    "text/markdown".into()
}
fn normal_priority() -> String {
    "normal".into()
}
fn message_type() -> String {
    "message".into()
}
fn yes() -> bool {
    true
}

impl JsonSchema for SendAttachment {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "SendAttachment".into()
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "type": "object",
            "properties": {
                "target": {"type": "string", "enum": ["global", "project", "parent", "session", "agent"]},
                "content": {"type": "string", "default": ""},
                "filename": {"type": "string", "default": ""},
                "document": {"type": "string", "default": ""},
                "media_type": {"type": "string", "default": "text/markdown"},
                "target_id": {"type": "string"},
                "from_session": {"type": "string"},
                "project_id": {"type": "string"},
                "priority": {"type": "string", "default": "normal"},
                "wake": {"type": "boolean"},
                "message_type": {"type": "string", "default": "message"},
                "metadata": {"type": "object"},
                "brief": {"type": "boolean", "default": true}
            },
            "required": []
        })
    }
}

pub(super) fn send_tool(
    pool: Arc<Pool>,
    wakes: Arc<dyn WakeDispatcher>,
    broker: Option<BroadcastBroker>,
) -> ToolDefinition {
    ToolDefinition::new(
        "send_attachment",
        "Send a message with one document attached. The message follows send_message for target, \
         wake, and fanout; each recipient of a project or global send gets its own copy. document \
         is the complete UTF-8 text, filename names it, and media_type is text/plain or \
         text/markdown. The daemon stores the document in the database with its byte size and \
         SHA-256 digest. A document over 262144 bytes is refused with attachment_too_large and \
         nothing is stored. Only the sender and that message's recipient can read the document, \
         with get_attachment. Brief responses report delivery_status as send_message does, \
         including sent_recipient_not_live with recipient_status for an expired recipient.",
        move |context, args: SendAttachment| {
            let pool = Arc::clone(&pool);
            let wakes = Arc::clone(&wakes);
            let broker = broker.clone();
            async move { Ok(send_attachment(pool, wakes, broker.as_ref(), context, args).await) }
        },
    )
}

async fn send_attachment(
    pool: Arc<Pool>,
    wakes: Arc<dyn WakeDispatcher>,
    broker: Option<&BroadcastBroker>,
    context: ToolContext,
    args: SendAttachment,
) -> Value {
    let draft = match AttachmentDraft::build(&args.filename, &args.media_type, &args.document) {
        Ok(draft) => draft,
        Err(error) => return refusal(error.code, &error.message),
    };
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
            "A verified caller is required to send an attachment.",
        );
    };
    let client = match pool.get().await {
        Ok(client) => client,
        Err(_) => return error(super::HUB_UNAVAILABLE),
    };
    let from = match resolve_session(
        &client,
        reference,
        context.project_id.as_deref().and_then(parse_id),
    )
    .await
    {
        Ok(from) => from,
        Err(problem) => return error(problem.message()),
    };
    let from_seat = match sender(&client, from).await {
        Ok(seat) => seat,
        Err(problem) => return error(problem.message()),
    };
    let system = from == system_session_id(from_seat.machine);
    let Some(kind) = args
        .target
        .or(from_seat.spawned.then_some(TargetKind::Parent))
    else {
        return refusal(
            "target_required",
            "target is required unless the caller is a spawned agent.",
        );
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
        system,
    )
    .await
    {
        Ok(project) => project,
        Err(problem) => return problem,
    };
    drop(client);
    let mailbox = Arc::new(Mailbox::new(Arc::clone(&pool), wakes));
    let service = MessagingService::new(
        Arc::clone(&mailbox),
        Arc::new(MailboxFacts(Arc::clone(&pool))),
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
        metadata: args.metadata.map(|metadata| metadata.into_iter().collect()),
        project_id: project,
    };
    match service.send_with_attachment(request, &draft).await {
        Ok(result) if result.error_code == Some(SENDER_MISMATCH) => refusal(
            SENDER_MISMATCH,
            result
                .error
                .as_deref()
                .unwrap_or("Sender session mismatch."),
        ),
        Ok(result) => {
            if let [recipient] = result.recipient_session_ids.as_slice()
                && (matches!(kind, TargetKind::Parent) || from_seat.parent == Some(*recipient))
            {
                write_parent_result(&pool, from, &args.content).await;
            }
            let failed_broadcasts = publish_messages(broker, from, &result.recipient_session_ids);
            send_result(
                &mailbox,
                result,
                args.brief,
                Some(draft.summary()),
                failed_broadcasts,
            )
            .await
        }
        Err(problem) => error(problem.message()),
    }
}

pub(super) async fn write_parent_result(pool: &Pool, sender: Uuid, content: &str) {
    let updated = pool
        .transaction(None, async |txn| {
            let updated = txn.execute(
                "UPDATE agent_runs SET result = $2, updated_at = statement_timestamp()
                 WHERE id = (SELECT id FROM agent_runs WHERE child_session_id = $1 ORDER BY created_at DESC LIMIT 1)",
                &[&sender, &content],
            ).await?;
            Ok::<_, gobby_core::postgres_pool::TransactionError>(updated)
        })
        .await
        .map_err(gobby_core::domain_error::DomainError::internal);
    if let Err(error) = updated {
        tracing::warn!(%sender, error_class = error.class().as_str(), "Could not store the agent run result");
    }
}

pub(super) fn publish_messages(
    broker: Option<&BroadcastBroker>,
    sender: Uuid,
    recipients: &[Uuid],
) -> Vec<Value> {
    let Some(broker) = broker else {
        return Vec::new();
    };
    let mut failures = Vec::new();
    for recipient in recipients {
        let event = json!({"type": "agent_message", "event": "message_sent", "from_session": sender,
            "to_session": recipient, "timestamp": chrono::Utc::now().to_rfc3339()});
        match Batch::new(vec![event.to_string()]) {
            Ok(batch) => broker.publish(&event, &batch),
            Err(_) => failures.push(json!({"recipient_session_id": recipient, "error": "Agent message event exceeds the WebSocket queue limit."})),
        }
    }
    failures
}

pub(super) fn target(kind: TargetKind, id: Option<&str>) -> Result<Target, Value> {
    match kind {
        TargetKind::Session | TargetKind::Agent => {
            let Some(id) = id.map(str::trim).filter(|id| !id.is_empty()) else {
                return Err(refusal(
                    "target_id_required",
                    &format!("target_id is required when target='{}'.", kind.name()),
                ));
            };
            Ok(if matches!(kind, TargetKind::Session) {
                Target::Session(id.into())
            } else {
                Target::Agent(id.into())
            })
        }
        _ if id.is_some() => Err(refusal(
            "target_id_forbidden",
            &format!("target_id is not allowed when target='{}'.", kind.name()),
        )),
        TargetKind::Global => Ok(Target::Global),
        TargetKind::Project => Ok(Target::Project),
        TargetKind::Parent => Ok(Target::Parent),
    }
}

pub(super) async fn project_scope(
    client: &tokio_postgres::Client,
    kind: TargetKind,
    explicit: Option<&str>,
    implicit: Option<&str>,
    system: bool,
) -> Result<Option<Uuid>, Value> {
    match kind {
        TargetKind::Global if explicit.is_some() => {
            return Err(refusal(
                "project_scope_forbidden",
                "project_id is not allowed when target='global'.",
            ));
        }
        TargetKind::Project if !system && explicit.is_some() => {
            return Err(refusal(
                "project_scope_forbidden",
                "project_id is not allowed for session-originated project broadcasts.",
            ));
        }
        TargetKind::Project if system && explicit.is_none() => {
            return Err(refusal(
                "project_scope_required",
                "project_id is required for system-originated project broadcasts.",
            ));
        }
        _ => {}
    }
    let Some(reference) = explicit.or(implicit) else {
        return Ok(None);
    };
    let id = parse_id(reference);
    let row = client
        .query_opt(
            "SELECT id FROM projects WHERE deleted_at IS NULL AND (id = $1 OR name = $2)
         ORDER BY (id = $1) DESC NULLS LAST, id LIMIT 1",
            &[&id, &reference],
        )
        .await
        .map_err(|_| error(super::HUB_UNAVAILABLE))?;
    let row = row.ok_or_else(|| error(&format!("Project target not found: {reference}")))?;
    row.try_get(0)
        .map(Some)
        .map_err(|_| error(super::HUB_UNAVAILABLE))
}

pub(super) async fn send_result(
    mailbox: &Mailbox,
    result: SendResult,
    brief: bool,
    attachment: Option<Value>,
    failed_ws_broadcasts: Vec<Value>,
) -> Value {
    let mut wake_results = Vec::with_capacity(result.wakes.len());
    for outcome in result.wakes {
        let mut details = outcome.details.as_object().cloned().unwrap_or_default();
        details.insert("message_id".into(), json!(outcome.message_id));
        details.insert("session_id".into(), json!(outcome.session_id));
        details.insert("delivered".into(), json!(outcome.delivered));
        wake_results.push(Value::Object(details));
    }
    let success = result.error.is_none();
    if !brief || !success {
        let message = match result.message_ids.as_slice() {
            [id] => match mailbox.get(*id).await {
                Ok(Some(message)) => match message_payload(&message) {
                    Ok(payload) => payload,
                    Err(_) => return error("Could not encode message metadata."),
                },
                Ok(None) => Value::Null,
                Err(problem) => return error(problem.message()),
            },
            _ => Value::Null,
        };
        let mut response = json!({
            "success": success, "message_ids": result.message_ids, "recipient_session_ids": result.recipient_session_ids,
            "broadcast_id": result.broadcast_id, "target": result.target, "target_id": result.target_id,
            "selector_metadata": result.selector_metadata, "wake_results": wake_results, "failed_broadcasts": [],
            "failed_ws_broadcasts": failed_ws_broadcasts, "message": message,
        });
        if let Some(attachment) = attachment {
            response["attachment"] = attachment;
        }
        if let Some(code) = result.error_code {
            response["error_code"] = json!(code);
        }
        if let Some(problem) = result.error {
            response["error"] = json!(problem);
        }
        return response;
    }
    let mut failures = Vec::new();
    let mut declined = false;
    let mut not_live = None;
    for outcome in &wake_results {
        if outcome["delivered"] == true {
            continue;
        }
        match outcome["decline_reason"].as_str() {
            Some("session_expired" | "session_not_live") => {
                not_live.get_or_insert(outcome);
            }
            Some(_) => declined = true,
            None => failures.push(outcome),
        }
    }
    let status = if !failures.is_empty() || !failed_ws_broadcasts.is_empty() {
        "sent_with_failures"
    } else if not_live.is_some() {
        "sent_recipient_not_live"
    } else if declined {
        "sent_with_declined_wakes"
    } else {
        "sent"
    };
    let mut response = json!({
        "success": true, "target": result.target, "recipient_count": result.recipient_session_ids.len(),
        "delivery_status": status, "message_ids": result.message_ids,
    });
    if let Some(attachment) = attachment {
        response["attachment"] = attachment;
    }
    if let Some(target) = result.target_id {
        response["target_id"] = json!(target);
    }
    if let Some(broadcast) = result.broadcast_id {
        response["broadcast_id"] = json!(broadcast);
    }
    if !failures.is_empty() {
        response["wake_failures"] = json!(failures);
    }
    if !failed_ws_broadcasts.is_empty() {
        response["failed_ws_broadcasts"] = json!(failed_ws_broadcasts);
    }
    if let Some(outcome) = not_live {
        response["recipient_status"] = outcome["session_status"].clone();
        response["message"] = json!(NOT_LIVE);
    }
    response
}

pub(super) fn message_payload(message: &Message) -> Result<Value, DumpError> {
    let metadata = message
        .metadata
        .as_ref()
        .map(|metadata| dumps(&Json::from(metadata), RAW_CANONICAL))
        .transpose()?;
    Ok(json!({
        "id": message.id, "from_session": message.from_session, "to_session": message.to_session,
        "content": message.content, "priority": message.priority, "message_type": message.message_type,
        "sent_at": message.sent_at.to_rfc3339(), "delivered_at": message.delivered_at.map(|at| at.to_rfc3339()),
        "metadata_json": metadata,
    }))
}

#[derive(Deserialize)]
struct GetAttachment {
    message_id: String,
}

impl JsonSchema for GetAttachment {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "GetAttachment".into()
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "type": "object",
            "properties": {"message_id": {"type": "string"}},
            "required": ["message_id"]
        })
    }
}

pub(super) fn get_tool(pool: Arc<Pool>) -> ToolDefinition {
    ToolDefinition::new(
        "get_attachment",
        "Retrieve the document attached to one inter-session message by message ID. Only the \
         message's sender or recipient can read it. Anyone else gets attachment_not_found, the \
         same response as a message with no attachment.",
        move |context, args: GetAttachment| {
            let pool = Arc::clone(&pool);
            async move { Ok(get_attachment(&pool, &context, args).await) }
        },
    )
    .read_only(true)
}

async fn get_attachment(pool: &Pool, context: &ToolContext, args: GetAttachment) -> Value {
    let Some(session) = context.session_id.as_deref().filter(|id| !id.is_empty()) else {
        return refusal(
            "missing_session_context",
            "No calling session is available for attachment retrieval.",
        );
    };
    let Some(session) = parse_id(session) else {
        return refusal("attachment_not_found", NOT_FOUND);
    };
    match &context.caller {
        Some(ToolCaller::Session { session_id, .. } | ToolCaller::Agent { session_id, .. })
            if parse_id(session_id) != Some(session) =>
        {
            return refusal("attachment_not_found", NOT_FOUND);
        }
        None => return refusal("attachment_not_found", NOT_FOUND),
        _ => {}
    }
    let Some(message) = parse_id(&args.message_id) else {
        return refusal("attachment_not_found", NOT_FOUND);
    };
    match get_for_caller(pool, message, session).await {
        Ok(Some(attachment)) => json!({"success": true, "attachment": attachment.to_dict()}),
        Ok(None) => refusal("attachment_not_found", NOT_FOUND),
        Err(error) => json!({"success": false, "error": error.message()}),
    }
}

pub(super) fn parse_id(raw: &str) -> Option<Uuid> {
    python_uuid(raw)?.parse().ok()
}

fn refusal(code: &str, error: &str) -> Value {
    json!({"success": false, "error": error, "error_code": code})
}

fn error(message: &str) -> Value {
    json!({"success": false, "error": message})
}

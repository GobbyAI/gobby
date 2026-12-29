//! The attachment MCP tools of `gobby-communications`: `send_attachment` and
//! `send_operator_attachment`.
//!
//! [`SendAttachmentTools`] is a separate [`ToolFamily`] contributing to the
//! `gobby-communications` server. Nothing registers it yet: the daemon's registry builds only
//! [`crate::mcp::CommsTools`], so these tools are not served until the wiring item adds this
//! family there and binds an [`AttachmentSend`] and an [`OperatorDirectory`].
//!
//! `send_attachment` admits the path ([`super::roots`]), reads its bytes through the held walk
//! within the seam's cap ([`AttachmentSend::max_bytes`], L14), guesses the content type, binds
//! the send to the calling session ([`super::outbound_session`]) and hands the bytes to the
//! seam. No refusal echoes the caller's path (L11).
//! A success is the payload without `success`, which the gateway adds; a stored send whose
//! status is not `sent` keeps `success: false` with the payload. Its own `ValueError` answers
//! carry `error_type`.
//!
//! `send_operator_attachment` passes the operator gate ([`super::operator`]), then sends as
//! `send_attachment` does with `metadata = {"platform_destination": <chat id>, "thread_id":
//! null}` and no explicit session. The gate's refusals carry no `error_type`; the inner send's
//! answers pass through unchanged. Daemon-run operator delivery uses the report owner.

use std::sync::Arc;

use gobby_core::mcp::{ToolCaller, ToolContext, ToolDefinition, ToolError, ToolFamily, ToolServer};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::operator::{
    DAEMON_RUN_REFUSED, OperatorDirectory, operator_destination,
    require_daemon_non_operator_channel,
};
use super::paths::path_text;
use super::roots::{AttachmentScope, admit_attachment_path, open_admitted};
use super::{
    ATTACHMENT_UNAVAILABLE, AttachmentOutcome, AttachmentSend, AttachmentSendRequest,
    MANAGER_UNAVAILABLE, OUTCOME_UNKNOWN, SendError, guess_content_type, outbound_session,
};
use crate::mcp::{CommsTools, SERVER_DESCRIPTION};

/// Python's `send_attachment` description.
pub const SEND_ATTACHMENT_DESCRIPTION: &str = "Send an existing local file to a communication \
    channel. The file must be inside the project checkout, one of its active or stale \
    registered worktrees, or the calling session's own agent workspace folder. session_id \
    defaults to the authenticated caller and cannot identify another session.";

/// Python's `send_operator_attachment` description.
pub const SEND_OPERATOR_ATTACHMENT_DESCRIPTION: &str = "Send an existing workspace file \
    directly to the enrolled operator's Telegram DM. Requires an explicit operator_messaging \
    grant in the installed agent definition. Takes no destination and preserves conversation \
    attachment state.";

const SEND_ATTACHMENT_TOOL: &str = "send_attachment";
const SEND_OPERATOR_ATTACHMENT_TOOL: &str = "send_operator_attachment";

/// `send_attachment`'s parameters, as Python's signature declares them.
#[derive(Deserialize, JsonSchema)]
struct SendAttachmentArgs {
    channel: String,
    file_path: String,
    #[serde(default)]
    #[schemars(default)]
    caption: String,
    session_id: Option<String>,
    filename: Option<String>,
    content_type: Option<String>,
    metadata: Option<Map<String, Value>>,
}

/// `send_operator_attachment`'s parameters, as Python's signature declares them: no session,
/// no metadata and no destination.
#[derive(Deserialize, JsonSchema)]
pub struct SendOperatorAttachmentArgs {
    pub channel: String,
    pub file_path: String,
    #[serde(default)]
    #[schemars(default)]
    pub caption: String,
    pub filename: Option<String>,
    pub content_type: Option<String>,
}

/// The daemon's report owner captures and acknowledges operator reports around the native send.
pub trait OperatorReportDelivery: Send + Sync {
    fn deliver<'a>(
        &'a self,
        context: &'a ToolContext,
        args: SendOperatorAttachmentArgs,
    ) -> BoxFut<'a, Value>;
}

/// What both tools share.
struct Shared {
    pool: Arc<Pool>,
    send: Arc<dyn AttachmentSend>,
    directory: Arc<dyn OperatorDirectory>,
    machine_id: String,
}

/// The two attachment tools over one send seam and one operator directory.
pub struct SendAttachmentTools {
    shared: Arc<Shared>,
    reports: Option<Arc<dyn OperatorReportDelivery>>,
}

impl SendAttachmentTools {
    /// The tools over `pool` (path roots and session references), `send` (the owner of the
    /// send), `directory` (the operator gate's lookups) and `machine_id`, this machine's id.
    pub fn new(
        pool: Arc<Pool>,
        send: Arc<dyn AttachmentSend>,
        directory: Arc<dyn OperatorDirectory>,
        machine_id: String,
    ) -> Self {
        Self {
            shared: Arc::new(Shared {
                pool,
                send,
                directory,
                machine_id,
            }),
            reports: None,
        }
    }

    /// Bind the daemon's report owner when composing the native communications tools.
    pub fn with_reports(mut self, reports: Arc<dyn OperatorReportDelivery>) -> Self {
        self.reports = Some(reports);
        self
    }
}

impl ToolFamily for SendAttachmentTools {
    fn server(&self) -> ToolServer {
        let send_shared = Arc::clone(&self.shared);
        let send = ToolDefinition::new(
            SEND_ATTACHMENT_TOOL,
            SEND_ATTACHMENT_DESCRIPTION,
            move |context: ToolContext, args: SendAttachmentArgs| {
                let shared = Arc::clone(&send_shared);
                async move { Ok::<Value, ToolError>(send_attachment(&shared, &context, args).await) }
            },
        );
        let operator_shared = Arc::clone(&self.shared);
        let report_delivery = self.reports.clone();
        let operator = ToolDefinition::new(
            SEND_OPERATOR_ATTACHMENT_TOOL,
            SEND_OPERATOR_ATTACHMENT_DESCRIPTION,
            move |context: ToolContext, args: SendOperatorAttachmentArgs| {
                let shared = Arc::clone(&operator_shared);
                let reports = report_delivery.clone();
                async move {
                    Ok::<Value, ToolError>(
                        send_operator_attachment(&shared, reports.as_deref(), &context, args).await,
                    )
                }
            },
        );
        ToolServer::new(CommsTools::SERVER, SERVER_DESCRIPTION, vec![send, operator])
    }
}

/// Python's `send_attachment`.
async fn send_attachment(
    shared: &Shared,
    context: &ToolContext,
    args: SendAttachmentArgs,
) -> Value {
    let SendAttachmentArgs {
        channel,
        file_path,
        caption,
        session_id,
        filename,
        content_type,
        metadata,
    } = args;
    let daemon = matches!(context.caller, Some(ToolCaller::DaemonOwned { .. }));
    if daemon
        && let Err(refusal) = require_daemon_non_operator_channel(
            &shared.pool,
            shared.directory.as_ref(),
            context,
            &channel,
        )
        .await
    {
        return failure(refusal);
    }
    let scope = AttachmentScope {
        machine_id: &shared.machine_id,
        project_id: context.project_id.as_deref(),
        caller: context.session_id.as_deref(),
    };
    let admitted = match admit_attachment_path(&shared.pool, &scope, &file_path).await {
        Ok(admitted) => admitted,
        Err(refusal) => return failure(&refusal.error_text()),
    };
    let Some(cap) = shared.send.max_bytes() else {
        return failure(ATTACHMENT_UNAVAILABLE);
    };
    // No link is admitted, so the caller's leaf is the resolved file's name.
    let source_name = admitted
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let content_type = match content_type.filter(|chosen| !chosen.is_empty()) {
        Some(chosen) => chosen,
        None => {
            let named = filename
                .as_deref()
                .filter(|name| !name.is_empty())
                .unwrap_or(&source_name);
            guess_content_type(named).to_owned()
        }
    };
    let session_id = match outbound_session(&shared.pool, context, session_id.as_deref()).await {
        Ok(session_id) => session_id,
        Err(refusal) => return refusal,
    };
    // Only a call whose session is admitted opens and reads the payload.
    let bytes = match open_admitted(admitted, cap).await {
        Ok(bytes) => bytes,
        Err(refusal) => return failure(&refusal.error_text()),
    };
    let request = AttachmentSendRequest {
        channel_name: channel,
        bytes,
        source_name,
        filename,
        content_type,
        caption,
        session_id,
        metadata,
    };
    if daemon
        && let Err(refusal) = require_daemon_non_operator_channel(
            &shared.pool,
            shared.directory.as_ref(),
            context,
            &request.channel_name,
        )
        .await
    {
        return failure(refusal);
    }
    send_answer(shared.send.send_attachment(&request).await)
}

/// Python's `send_operator_attachment`.
async fn send_operator_attachment(
    shared: &Shared,
    reports: Option<&dyn OperatorReportDelivery>,
    context: &ToolContext,
    args: SendOperatorAttachmentArgs,
) -> Value {
    if matches!(context.caller, Some(ToolCaller::DaemonOwned { .. })) {
        return match reports {
            Some(reports) => reports.deliver(context, args).await,
            None => failure(DAEMON_RUN_REFUSED),
        };
    }
    let SendOperatorAttachmentArgs {
        channel,
        file_path,
        caption,
        filename,
        content_type,
    } = args;
    let caller = context.session_id.as_deref();
    let chat_id = match operator_destination(shared.directory.as_ref(), caller, &channel).await {
        Ok(chat_id) => chat_id,
        Err(refusal) => return failure(&refusal),
    };
    let mut metadata = Map::new();
    metadata.insert("platform_destination".to_owned(), Value::String(chat_id));
    metadata.insert("thread_id".to_owned(), Value::Null);
    let inner = SendAttachmentArgs {
        channel,
        // Python hands the inner send `str(Path(file_path))`; it is resolved as Python resolves
        // it, and no refusal echoes it (L11).
        file_path: path_text(&file_path),
        caption,
        session_id: None,
        filename,
        content_type,
        metadata: Some(metadata),
    };
    send_attachment(shared, context, inner).await
}

/// The tool answer to a send the seam answered: Python's projection of the message (`id`,
/// `status`, `platform_message_id`, `content`, `error`) and attachment (`id`, `message_id`,
/// `filename`, `content_type`, `size_bytes`, `platform_url`), without `success` when the
/// status is `sent` and with `success: false` otherwise; Python's `ValueError` answers with
/// `error_type`; another exception's text alone; and the fixed texts of an unavailable owner
/// or an unknown outcome.
pub fn send_answer(outcome: Result<AttachmentOutcome, SendError>) -> Value {
    match outcome {
        Ok(AttachmentOutcome::Sent {
            message,
            attachment,
        }) => json!({
            "message": project(&message, MESSAGE_FIELDS),
            "attachment": project(&attachment, ATTACHMENT_FIELDS),
        }),
        Ok(AttachmentOutcome::Failed {
            message,
            attachment,
            error: _,
        }) => json!({
            "success": false,
            "message": project(&message, MESSAGE_FIELDS),
            "attachment": project(&attachment, ATTACHMENT_FIELDS),
        }),
        Ok(AttachmentOutcome::NotFound(error)) => json!({
            "success": false,
            "error": error,
            "error_type": "ChannelNotFoundError",
        }),
        Ok(AttachmentOutcome::Invalid { error, error_type }) => json!({
            "success": false,
            "error": error,
            "error_type": error_type,
        }),
        Err(SendError::Raised(error)) => failure(&error),
        Err(SendError::Unavailable) => failure(MANAGER_UNAVAILABLE),
        Err(SendError::Unknown) => failure(OUTCOME_UNKNOWN),
    }
}

/// The message fields Python's answer projects.
const MESSAGE_FIELDS: &[&str] = &["id", "status", "platform_message_id", "content", "error"];

/// The attachment fields Python's answer projects.
const ATTACHMENT_FIELDS: &[&str] = &[
    "id",
    "message_id",
    "filename",
    "content_type",
    "size_bytes",
    "platform_url",
];

/// `fields` of `row`, each null when the row lacks it.
fn project(row: &Map<String, Value>, fields: &[&str]) -> Value {
    Value::Object(
        fields
            .iter()
            .map(|&field| {
                (
                    field.to_owned(),
                    row.get(field).cloned().unwrap_or(Value::Null),
                )
            })
            .collect(),
    )
}

fn failure(error: &str) -> Value {
    json!({"success": false, "error": error})
}

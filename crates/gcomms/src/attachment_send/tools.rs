//! The attachment MCP tools of `gobby-communications`: `send_attachment` and
//! `send_operator_attachment`.
//!
//! [`SendAttachmentTools`] is a separate [`ToolFamily`] contributing to the
//! `gobby-communications` server. Nothing registers it yet: the daemon's registry builds only
//! [`crate::mcp::CommsTools`], so these tools are not served until the wiring item adds this
//! family there and binds an [`AttachmentSend`] and an [`OperatorDirectory`].
//!
//! `send_attachment` admits the path ([`super::roots`]), guesses the content type, binds the
//! send to the calling session ([`super::outbound_session`]) and hands the send to the seam.
//! A success is the payload without `success`, which the gateway adds; a stored send whose
//! status is not `sent` keeps `success: false` with the payload. Its own `ValueError` answers
//! carry `error_type`.
//!
//! `send_operator_attachment` passes the operator gate ([`super::operator`]), then sends as
//! `send_attachment` does with `metadata = {"platform_destination": <chat id>, "thread_id":
//! null}` and no explicit session. The gate's refusals carry no `error_type`; the inner send's
//! answers pass through unchanged. A daemon-run caller is refused before any lookup.

use std::sync::Arc;

use gobby_core::mcp::{ToolContext, ToolDefinition, ToolError, ToolFamily, ToolServer};
use gobby_core::postgres_pool::Pool;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::operator::OperatorDirectory;
use super::{AttachmentOutcome, AttachmentSend, NOT_IMPLEMENTED, SendError};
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
struct SendOperatorAttachmentArgs {
    channel: String,
    file_path: String,
    #[serde(default)]
    #[schemars(default)]
    caption: String,
    filename: Option<String>,
    content_type: Option<String>,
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
        }
    }
}

impl ToolFamily for SendAttachmentTools {
    fn server(&self) -> ToolServer {
        let send_shared = Arc::clone(&self.shared);
        let send = ToolDefinition::new(
            SEND_ATTACHMENT_TOOL,
            NOT_IMPLEMENTED,
            move |context: ToolContext, args: SendAttachmentArgs| {
                let shared = Arc::clone(&send_shared);
                async move { Ok::<Value, ToolError>(send_attachment(&shared, &context, args).await) }
            },
        );
        let operator_shared = Arc::clone(&self.shared);
        let operator = ToolDefinition::new(
            SEND_OPERATOR_ATTACHMENT_TOOL,
            NOT_IMPLEMENTED,
            move |context: ToolContext, args: SendOperatorAttachmentArgs| {
                let shared = Arc::clone(&operator_shared);
                async move {
                    Ok::<Value, ToolError>(send_operator_attachment(&shared, &context, args).await)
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
    let _ = (
        context,
        channel,
        file_path,
        caption,
        session_id,
        filename,
        content_type,
        metadata,
    );
    stub_answer(shared)
}

/// Python's `send_operator_attachment`.
async fn send_operator_attachment(
    shared: &Shared,
    context: &ToolContext,
    args: SendOperatorAttachmentArgs,
) -> Value {
    let SendOperatorAttachmentArgs {
        channel,
        file_path,
        caption,
        filename,
        content_type,
    } = args;
    let _ = (context, channel, file_path, caption, filename, content_type);
    stub_answer(shared)
}

/// The tool answer to a send the seam answered: Python's projection of the message (`id`,
/// `status`, `platform_message_id`, `content`, `error`) and attachment (`id`, `message_id`,
/// `filename`, `content_type`, `size_bytes`, `platform_url`), without `success` when the
/// status is `sent` and with `success: false` otherwise; Python's `ValueError` answers with
/// `error_type`; another exception's text alone; and the fixed texts of an unavailable owner
/// or an unknown outcome.
pub fn send_answer(outcome: Result<AttachmentOutcome, SendError>) -> Value {
    let _ = outcome;
    failure(NOT_IMPLEMENTED)
}

fn stub_answer(shared: &Shared) -> Value {
    let Shared {
        pool,
        send,
        directory,
        machine_id,
    } = shared;
    let _ = (pool, send, directory, machine_id);
    failure(NOT_IMPLEMENTED)
}

fn failure(error: &str) -> Value {
    json!({"success": false, "error": error})
}

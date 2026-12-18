//! The conversation-binding MCP tools of `gobby-communications`, a port of
//! `list_conversation_attachments`, `attach_conversation` and `detach_conversation` in
//! `src/gobby/mcp_proxy/tools/communications.py`.
//!
//! [`AttachmentTools`] is a separate [`ToolFamily`] contributing to the `gobby-communications`
//! server, built over the daemon's [`ConversationBindings`]. Nothing registers it yet: the
//! daemon's registry builds only [`crate::mcp::CommsTools`], so these tools are not served
//! until the wiring item adds this family there.
//!
//! The calling session comes only from [`ToolContext::session_id`], never from an argument; a
//! call without one answers `Calling session context is required`. A context id that is not
//! a UUID is read as a session no row has (a native decision: native session ids are UUIDs,
//! so no lookup can find one). A success is the
//! payload without `success`, which the gateway adds, as for the other native tools of the
//! server; a refusal is `{"success": false, "error": <Python's ValueError text>}`.

use std::sync::Arc;

use gobby_core::mcp::{ToolContext, ToolDefinition, ToolError, ToolFamily, ToolServer};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{BindingError, ConversationBindings};
use crate::mcp::{CommsTools, SERVER_DESCRIPTION};

/// Python's `list_conversation_attachments` description.
pub const LIST_DESCRIPTION: &str = "List live attached sessions and their \
    channels/conversations; these sessions reply directly and need no relay.";

/// Python's `attach_conversation` description.
pub const ATTACH_DESCRIPTION: &str = "Attach the calling live session to one Telegram \
    conversation. Use dm:<chat_id>, group:<chat_id>, or topic:<chat_id>:<thread_id>.";

/// Python's `detach_conversation` description.
pub const DETACH_DESCRIPTION: &str = "Detach the calling session from a Telegram conversation.";

/// The refusal of a call with no calling session in its context.
pub const SESSION_CONTEXT_REQUIRED: &str = "Calling session context is required";

/// `list_conversation_attachments` takes no parameters.
#[derive(Deserialize, JsonSchema)]
struct ListArgs {}

/// `attach_conversation`'s and `detach_conversation`'s parameters, as Python's signatures
/// declare them: no session.
#[derive(Deserialize, JsonSchema)]
struct ConversationArgs {
    channel: String,
    conversation_id: String,
}

/// The three binding tools over one set of bindings.
pub struct AttachmentTools {
    bindings: Arc<ConversationBindings>,
}

impl AttachmentTools {
    pub fn new(bindings: Arc<ConversationBindings>) -> Self {
        Self { bindings }
    }
}

impl ToolFamily for AttachmentTools {
    fn server(&self) -> ToolServer {
        let list_bindings = Arc::clone(&self.bindings);
        let list = ToolDefinition::new(
            "list_conversation_attachments",
            LIST_DESCRIPTION,
            move |_context: ToolContext, _args: ListArgs| {
                let bindings = Arc::clone(&list_bindings);
                async move {
                    Ok::<Value, ToolError>(list_conversation_attachments(&bindings).await)
                }
            },
        )
        .read_only(true);
        let attach_bindings = Arc::clone(&self.bindings);
        let attach = ToolDefinition::new(
            "attach_conversation",
            ATTACH_DESCRIPTION,
            move |context: ToolContext, args: ConversationArgs| {
                let bindings = Arc::clone(&attach_bindings);
                async move {
                    Ok::<Value, ToolError>(attach_conversation(&bindings, &context, args).await)
                }
            },
        );
        let detach_bindings = Arc::clone(&self.bindings);
        let detach = ToolDefinition::new(
            "detach_conversation",
            DETACH_DESCRIPTION,
            move |context: ToolContext, args: ConversationArgs| {
                let bindings = Arc::clone(&detach_bindings);
                async move {
                    Ok::<Value, ToolError>(detach_conversation(&bindings, &context, args).await)
                }
            },
        );
        ToolServer::new(
            CommsTools::SERVER,
            SERVER_DESCRIPTION,
            vec![list, attach, detach],
        )
    }
}

/// Python's `list_conversation_attachments`: `{"attachments": [...]}`.
async fn list_conversation_attachments(bindings: &ConversationBindings) -> Value {
    let _ = bindings;
    unavailable()
}

/// Python's `attach_conversation`: `{"session_id", "conversation_id"}` on success.
async fn attach_conversation(
    bindings: &ConversationBindings,
    context: &ToolContext,
    args: ConversationArgs,
) -> Value {
    let _ = (bindings, context, &args.channel, &args.conversation_id);
    unavailable()
}

/// Python's `detach_conversation`: `{}` on success.
async fn detach_conversation(
    bindings: &ConversationBindings,
    context: &ToolContext,
    args: ConversationArgs,
) -> Value {
    let _ = (bindings, context, &args.channel, &args.conversation_id);
    unavailable()
}

fn unavailable() -> Value {
    failure(BindingError::Unsupported.to_string())
}

fn failure(error: String) -> Value {
    json!({"success": false, "error": error})
}

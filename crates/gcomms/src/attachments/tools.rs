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
//! server; a refusal is `{"success": false, "error": <Python's ValueError text>}`. A store
//! failure answers the fixed [`STORE_UNAVAILABLE`] text: no driver or error text reaches the
//! caller or the log, which names only the tool and the failure's kind.

use std::sync::Arc;

use gobby_core::mcp::{ToolCaller, ToolContext, ToolDefinition, ToolError, ToolFamily, ToolServer};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{BindingError, ConversationBindings, Refusal};
use crate::mcp::{CommsTools, SERVER_DESCRIPTION};
use crate::store::StoreError;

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

/// The answer to a call whose channel, session or target store request failed. Fixed text:
/// a store error's own text can carry driver detail, so it is never answered.
pub const STORE_UNAVAILABLE: &str = "Conversation binding storage is unavailable";

const LIST_TOOL: &str = "list_conversation_attachments";
const ATTACH_TOOL: &str = "attach_conversation";
const DETACH_TOOL: &str = "detach_conversation";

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
            LIST_TOOL,
            LIST_DESCRIPTION,
            move |context: ToolContext, _args: ListArgs| {
                let bindings = Arc::clone(&list_bindings);
                async move {
                    Ok::<Value, ToolError>(list_conversation_attachments(&bindings, &context).await)
                }
            },
        )
        .read_only(true);
        let attach_bindings = Arc::clone(&self.bindings);
        let attach = ToolDefinition::new(
            ATTACH_TOOL,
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
            DETACH_TOOL,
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
async fn list_conversation_attachments(
    bindings: &ConversationBindings,
    context: &ToolContext,
) -> Value {
    let Some((_, project)) = session_scope(context) else {
        return json!({"attachments": []});
    };
    match bindings.list_for_project(project).await {
        Ok(attachments) => json!({"attachments": attachments}),
        Err(error) => binding_failure(LIST_TOOL, &error),
    }
}

/// Python's `attach_conversation`: `{"session_id", "conversation_id"}` on success, the
/// session id as the context gave it.
async fn attach_conversation(
    bindings: &ConversationBindings,
    context: &ToolContext,
    args: ConversationArgs,
) -> Value {
    let Some(raw_session_id) = context.session_id.as_deref() else {
        return failure(SESSION_CONTEXT_REQUIRED.to_owned());
    };
    let Some((session_id, project)) = session_scope(context) else {
        return refused(Refusal::LiveSessionRequired);
    };
    if let Err(error) =
        check_project(bindings, session_id, project, Refusal::LiveSessionRequired).await
    {
        return binding_failure(ATTACH_TOOL, &error);
    }
    match bindings
        .attach_conversation(&args.channel, &args.conversation_id, session_id)
        .await
    {
        Ok(()) => json!({
            "session_id": raw_session_id,
            "conversation_id": args.conversation_id,
        }),
        Err(error) => binding_failure(ATTACH_TOOL, &error),
    }
}

/// Python's `detach_conversation`: `{}` on success.
async fn detach_conversation(
    bindings: &ConversationBindings,
    context: &ToolContext,
    args: ConversationArgs,
) -> Value {
    if context.session_id.is_none() {
        return failure(SESSION_CONTEXT_REQUIRED.to_owned());
    }
    let Some((session_id, project)) = session_scope(context) else {
        return refused(Refusal::NotAttachedToSession);
    };
    if let Err(error) =
        check_project(bindings, session_id, project, Refusal::NotAttachedToSession).await
    {
        return binding_failure(DETACH_TOOL, &error);
    }
    match bindings
        .detach_conversation(&args.channel, &args.conversation_id, session_id)
        .await
    {
        Ok(()) => json!({}),
        Err(error) => binding_failure(DETACH_TOOL, &error),
    }
}

/// A refusal answers Python's text; a store failure answers [`STORE_UNAVAILABLE`] and logs
/// only the tool and the failure's kind.
fn session_scope(context: &ToolContext) -> Option<(Uuid, Uuid)> {
    let (session, project) = match context.caller.as_ref()? {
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
    if context.session_id.as_ref() != Some(session) {
        return None;
    }
    Some((
        Uuid::parse_str(session).ok()?,
        Uuid::parse_str(project).ok()?,
    ))
}

async fn check_project(
    bindings: &ConversationBindings,
    session: Uuid,
    project: Uuid,
    refusal: Refusal,
) -> Result<(), BindingError> {
    let row = bindings.comms.session(session).await?;
    if row.is_some_and(|row| row.project_id == Some(project)) {
        Ok(())
    } else {
        Err(refusal.into())
    }
}

fn binding_failure(tool: &'static str, error: &BindingError) -> Value {
    match error {
        BindingError::Refused(refusal) => refused(*refusal),
        BindingError::Store(store) => {
            tracing::warn!(
                tool,
                kind = store_failure_kind(store),
                "conversation binding store request failed"
            );
            failure(STORE_UNAVAILABLE.to_owned())
        }
        BindingError::Unsupported => failure(BindingError::Unsupported.to_string()),
    }
}

/// A fixed name for the store failure, never its text.
fn store_failure_kind(error: &StoreError) -> &'static str {
    match error {
        StoreError::Pool(_) => "pool",
        StoreError::Read(_) => "query",
        StoreError::Direction => "row",
        StoreError::QuestionClaim(_) => "question_claim",
        StoreError::Transaction(_) => "transaction",
        StoreError::Insert => "insert",
        StoreError::Generation(_) => "generation",
        StoreError::MailboxConflict => "mailbox",
    }
}

fn refused(refusal: Refusal) -> Value {
    failure(refusal.to_string())
}

fn failure(error: String) -> Value {
    json!({"success": false, "error": error})
}

#[cfg(test)]
mod tests {
    use gobby_core::postgres_pool::{PoolError, TransactionError};
    use uuid::Uuid;

    use super::store_failure_kind;
    use crate::store::StoreError;

    /// The kinds that predate the decision store keep their names, and each later kind has
    /// its own fixed name.
    #[test]
    fn store_failure_kinds_are_fixed_names() {
        let kinds = [
            (StoreError::Pool(PoolError::AcquireTimeout), "pool"),
            (StoreError::Direction, "row"),
            (
                StoreError::Transaction(TransactionError::Aborted),
                "transaction",
            ),
            (StoreError::Insert, "insert"),
            (StoreError::Generation(Uuid::nil()), "generation"),
            (StoreError::MailboxConflict, "mailbox"),
        ];
        for (error, kind) in kinds {
            assert_eq!(store_failure_kind(&error), kind, "{error:?}");
        }
    }
}

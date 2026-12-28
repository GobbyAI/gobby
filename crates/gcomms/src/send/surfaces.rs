//! Dormant entry points for the send contracts.

use std::collections::BTreeMap;
use std::sync::Arc;

use gobby_core::mcp::{ToolCaller, ToolContext, ToolDefinition, ToolError, ToolFamily, ToolServer};
use gobby_core::postgres_pool::Pool;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::{CommsSend, SendError, SendOutcome, SendRequest};
use crate::attachment_send::operator::{
    DIRECTORY_UNAVAILABLE, OperatorDirectory, operator_conversation, operator_destination,
    require_daemon_non_operator_channel,
};
use crate::attachment_send::outbound_session;
use crate::mcp::{CommsTools, SERVER_DESCRIPTION};

pub use super::http::http_router;

/// The dormant send tools, separate from the registered communications family.
pub struct SendTools {
    pool: Arc<Pool>,
    send: Arc<dyn CommsSend>,
    directory: Arc<dyn OperatorDirectory>,
}

impl SendTools {
    /// Construct a tool family against the native send owner and operator directory.
    pub fn new(
        pool: Arc<Pool>,
        send: Arc<dyn CommsSend>,
        directory: Arc<dyn OperatorDirectory>,
    ) -> Self {
        Self {
            pool,
            send,
            directory,
        }
    }
}

impl ToolFamily for SendTools {
    fn server(&self) -> ToolServer {
        let (pool, send, directory) = (
            Arc::clone(&self.pool),
            Arc::clone(&self.send),
            Arc::clone(&self.directory),
        );
        let text = ToolDefinition::new(
            "send_message",
            "Send a message to a configured channel.",
            move |context: ToolContext, args: MessageArgs| {
                let (pool, send, directory) =
                    (Arc::clone(&pool), Arc::clone(&send), Arc::clone(&directory));
                async move {
                    Ok::<Value, ToolError>(
                        send_message(&pool, &*send, &*directory, context, args).await,
                    )
                }
            },
        );
        let (directory, send) = (Arc::clone(&self.directory), Arc::clone(&self.send));
        let operator = ToolDefinition::new(
            "send_operator_message",
            "Send a direct operator message.",
            move |context: ToolContext, args: OperatorMessageArgs| {
                let (directory, send) = (Arc::clone(&directory), Arc::clone(&send));
                async move {
                    Ok::<Value, ToolError>(
                        send_operator_message(&*directory, &*send, context, args).await,
                    )
                }
            },
        );
        let send = Arc::clone(&self.send);
        let proactive = ToolDefinition::new(
            "send_proactive_message",
            "Send to an existing proactive conversation.",
            move |context: ToolContext, args: ProactiveArgs| {
                let send = Arc::clone(&send);
                async move { Ok::<Value, ToolError>(send_proactive(&*send, &context, args).await) }
            },
        );
        let directory = Arc::clone(&self.directory);
        let discovery = ToolDefinition::new(
            "resolve_operator_conversation",
            "Look up the enrolled operator conversation.",
            move |_: ToolContext, args: ConversationArgs| {
                let directory = Arc::clone(&directory);
                async move {
                    Ok::<Value, ToolError>(resolve_conversation(&*directory, &args.channel).await)
                }
            },
        )
        .read_only(true);
        ToolServer::new(
            CommsTools::SERVER,
            SERVER_DESCRIPTION,
            vec![text, operator, proactive, discovery],
        )
    }
}

#[derive(Deserialize, JsonSchema)]
struct MessageArgs {
    channel: String,
    content: String,
    session_id: Option<String>,
    thread_id: Option<String>,
    #[serde(default = "text_content_type")]
    content_type: String,
    inline_keyboard: Option<Vec<Vec<BTreeMap<String, String>>>>,
    #[serde(default = "default_callback_ttl")]
    callback_ttl_seconds: i64,
    link_preview_options: Option<BTreeMap<String, PreviewValue>>,
}

#[derive(Deserialize, JsonSchema, Serialize)]
#[serde(untagged)]
enum PreviewValue {
    Enabled(bool),
    Text(String),
}

#[derive(Deserialize, JsonSchema)]
struct OperatorMessageArgs {
    channel: String,
    content: String,
}

#[derive(Deserialize, JsonSchema)]
struct ProactiveArgs {
    channel: String,
    conversation_id: String,
    content: String,
    #[serde(default = "text_content_type")]
    content_type: String,
}

#[derive(Deserialize, JsonSchema)]
struct ConversationArgs {
    channel: String,
}

fn text_content_type() -> String {
    "text".to_owned()
}

fn default_callback_ttl() -> i64 {
    300
}

fn refusal(error: &str) -> Value {
    json!({"success": false, "error": error})
}

fn daemon_free_text_refusal() -> Value {
    json!({"success": false, "code": "forbidden",
           "error": "Daemon-run steps may send only operator attachments"})
}

async fn send_message(
    pool: &Pool,
    send: &dyn CommsSend,
    directory: &dyn OperatorDirectory,
    context: ToolContext,
    args: MessageArgs,
) -> Value {
    let daemon = matches!(context.caller, Some(ToolCaller::DaemonOwned { .. }));
    let session_id = match outbound_session(pool, &context, args.session_id.as_deref()).await {
        Ok(session_id) => session_id,
        Err(response) => return response,
    };
    if daemon
        && require_daemon_non_operator_channel(pool, directory, &context, &args.channel)
            .await
            .is_err()
    {
        return daemon_free_text_refusal();
    }
    let mut metadata = Map::new();
    if let Some(thread_id) = args.thread_id.filter(|id| !id.is_empty()) {
        metadata.insert("thread_id".to_owned(), json!(thread_id));
    }
    if args.content_type != "text" {
        metadata.insert("content_type".to_owned(), json!(args.content_type));
    }
    let callback_project_id = args.inline_keyboard.as_ref().and(context.project_id);
    if let Some(keyboard) = args.inline_keyboard {
        metadata.insert("inline_keyboard".to_owned(), json!(keyboard));
        metadata.insert(
            "callback_ttl_seconds".to_owned(),
            json!(args.callback_ttl_seconds),
        );
    }
    if let Some(options) = args.link_preview_options {
        metadata.insert("link_preview_options".to_owned(), json!(options));
    }
    let request = SendRequest::Message {
        channel_name: args.channel,
        content: args.content,
        session_id,
        metadata: (!metadata.is_empty()).then_some(metadata),
        callback_project_id,
    };
    let result = send.send(&request).await;
    if daemon
        && matches!(
            &result,
            Ok(SendOutcome::Failed { .. } | SendOutcome::NotFound(_) | SendOutcome::Invalid { .. })
                | Err(SendError::Raised(_))
        )
    {
        return refusal("Message delivery failed");
    }
    tool_result(result, true, false)
}

async fn send_operator_message(
    directory: &dyn OperatorDirectory,
    send: &dyn CommsSend,
    context: ToolContext,
    args: OperatorMessageArgs,
) -> Value {
    if matches!(context.caller, Some(ToolCaller::DaemonOwned { .. })) {
        return daemon_free_text_refusal();
    }
    let destination =
        match operator_destination(directory, context.session_id.as_deref(), &args.channel).await {
            Ok(destination) => destination,
            Err(error) => return refusal(&error),
        };
    let request = SendRequest::Message {
        channel_name: args.channel,
        content: args.content,
        session_id: context.session_id,
        metadata: Some(Map::from_iter([
            ("platform_destination".to_owned(), json!(destination)),
            ("thread_id".to_owned(), Value::Null),
            ("content_type".to_owned(), json!("text/markdown")),
        ])),
        callback_project_id: None,
    };
    tool_result(send.send(&request).await, false, false)
}

async fn send_proactive(send: &dyn CommsSend, context: &ToolContext, args: ProactiveArgs) -> Value {
    let caller = match &context.caller {
        Some(ToolCaller::Session { session_id, .. } | ToolCaller::Agent { session_id, .. }) => {
            Some(session_id.as_str())
        }
        _ => context.session_id.as_deref(),
    };
    tracing::info!(caller_session_id = ?caller, "Proactive communications send requested");
    let request = SendRequest::Proactive {
        channel_name: args.channel,
        content: args.content,
        conversation_id: args.conversation_id,
        content_type: args.content_type,
    };
    tool_result(send.send(&request).await, false, true)
}

async fn resolve_conversation(directory: &dyn OperatorDirectory, channel: &str) -> Value {
    let destination = match operator_conversation(directory, channel).await {
        Ok(destination) => destination,
        Err(error) => return refusal(&error),
    };
    let conversation_id = format!("dm:{}", destination.chat_id);
    let Ok(session) = directory
        .attached_session(destination.channel.id, &conversation_id)
        .await
    else {
        return refusal(DIRECTORY_UNAVAILABLE);
    };
    json!({"channel": destination.channel.name, "conversation_id": conversation_id,
           "identity_id": destination.identity_id, "session_id": session})
}

fn tool_result(
    result: Result<SendOutcome, SendError>,
    typed_errors: bool,
    proactive: bool,
) -> Value {
    let (success, message, error) = match result {
        Ok(SendOutcome::Sent(message)) => (true, message, None),
        Ok(SendOutcome::Failed { message, error }) => (false, message, error),
        Ok(SendOutcome::NotFound(error)) if typed_errors => {
            return json!({
                "success": false, "error": error, "error_type": "ChannelNotFoundError",
            });
        }
        Ok(SendOutcome::Invalid { error, error_type }) if typed_errors => {
            return json!({
                "success": false, "error": error, "error_type": error_type,
            });
        }
        Ok(SendOutcome::NotFound(error) | SendOutcome::Invalid { error, .. })
        | Err(SendError::Raised(error)) => return refusal(&error),
        Err(SendError::Unavailable) => return refusal("Communications manager not available"),
        Err(SendError::Unknown) => return refusal("Communications send outcome is unknown"),
    };
    let mut response = Map::from_iter([
        ("message_id".to_owned(), json!(message.get("id"))),
        ("error".to_owned(), json!(error)),
    ]);
    if !success {
        response.insert("success".to_owned(), Value::Bool(false));
    }
    if proactive {
        response.insert(
            "platform_message_id".to_owned(),
            json!(message.get("platform_message_id")),
        );
        response.insert("status".to_owned(), json!(message.get("status")));
    }
    Value::Object(response)
}

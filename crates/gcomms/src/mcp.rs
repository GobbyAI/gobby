//! The communications MCP tools. Dormant by compiled default: every tool routes Proxy until a
//! routing override names it Native.

use std::sync::Arc;

use gobby_core::mcp::{ToolContext, ToolDefinition, ToolError, ToolFamily, ToolServer};
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_core::session_ref::{SessionRefError, resolve_reference};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::model::Direction;
use crate::store::{self, MessageQuery, StoreError};

/// Python's registry description (`mcp_proxy/tools/communications.py`).
/// Shared description for tool families contributing to the communications server.
pub const SERVER_DESCRIPTION: &str = "Tools for interacting with external communication channels \
    (e.g., Slack, Discord, Email) - send_message, send_attachment, list_channels, \
    get_messages, and channel management";

/// `get_messages`'s parameters, as Python's signature declares them.
#[derive(Deserialize, JsonSchema)]
struct GetMessagesArgs {
    channel: Option<String>,
    session_id: Option<String>,
    direction: Option<Direction>,
    #[serde(default = "default_limit")]
    #[schemars(default = "default_limit")]
    limit: i64,
}

fn default_limit() -> i64 {
    50
}

/// `link_identity`'s parameters, as Python's signature declares them.
#[derive(Deserialize, JsonSchema)]
struct LinkIdentityArgs {
    channel: String,
    external_user_id: String,
    session_id: String,
}

/// `list_identities`'s parameters, as Python's signature declares them.
#[derive(Deserialize, JsonSchema)]
struct ListIdentitiesArgs {
    session_id: Option<String>,
    channel: Option<String>,
}

/// `unlink_identity`'s parameters, as Python's signature declares them.
#[derive(Deserialize, JsonSchema)]
struct UnlinkIdentityArgs {
    identity_id: String,
}

/// The native `gobby-communications` tools.
pub struct CommsTools {
    pool: Arc<Pool>,
}

impl CommsTools {
    pub const SERVER: &str = "gobby-communications";

    pub fn new(pool: Arc<Pool>) -> Self {
        Self { pool }
    }
}

impl ToolFamily for CommsTools {
    fn server(&self) -> ToolServer {
        let pool = Arc::clone(&self.pool);
        let get_messages = ToolDefinition::new(
            "get_messages",
            "Get message history for a channel.",
            move |context: ToolContext, args: GetMessagesArgs| {
                let pool = Arc::clone(&pool);
                async move { Ok::<Value, ToolError>(get_messages(&pool, &context, args).await) }
            },
        )
        .read_only(true);
        let link_pool = Arc::clone(&self.pool);
        let link_identity = ToolDefinition::new(
            "link_identity",
            "Manually link an external user to a Gobby session.",
            move |context: ToolContext, args: LinkIdentityArgs| {
                let pool = Arc::clone(&link_pool);
                async move { Ok::<Value, ToolError>(link_identity(&pool, &context, args).await) }
            },
        );
        let list_pool = Arc::clone(&self.pool);
        let list_identities = ToolDefinition::new(
            "list_identities",
            "List identity mappings with optional filters.",
            move |context: ToolContext, args: ListIdentitiesArgs| {
                let pool = Arc::clone(&list_pool);
                async move { Ok::<Value, ToolError>(list_identities(&pool, &context, args).await) }
            },
        )
        .read_only(true);
        let unlink_pool = Arc::clone(&self.pool);
        let unlink_identity = ToolDefinition::new(
            "unlink_identity",
            "Remove session link from an identity.",
            move |_context: ToolContext, args: UnlinkIdentityArgs| {
                let pool = Arc::clone(&unlink_pool);
                async move { Ok::<Value, ToolError>(unlink_identity(&pool, args).await) }
            },
        );
        ToolServer::new(
            Self::SERVER,
            SERVER_DESCRIPTION,
            vec![
                get_messages,
                link_identity,
                list_identities,
                unlink_identity,
            ],
        )
    }
}

/// Python's `link_identity`: the channel by name, then the identity by external user, then
/// the session reference. Each refusal answers before the next lookup.
async fn link_identity(pool: &Pool, context: &ToolContext, args: LinkIdentityArgs) -> Value {
    let channel = match store::channel_id_by_name(pool, &args.channel).await {
        Ok(Some(id)) => id,
        Ok(None) => return failure(format!("Channel '{}' not found", args.channel)),
        Err(error) => return failure(store_error(&error)),
    };
    let identity = match store::identity_id_by_external(pool, channel, &args.external_user_id).await
    {
        Ok(Some(id)) => id,
        Ok(None) => {
            return failure(format!(
                "Identity for '{}' not found",
                args.external_user_id
            ));
        }
        Err(error) => return failure(store_error(&error)),
    };
    let session = match resolve_session(pool, &args.session_id, context).await {
        Ok(id) => id,
        Err(refusal) => return refusal,
    };
    let identity = identity.to_string();
    match store::set_identity_session(pool, &identity, Some(session)).await {
        Ok(()) => json!({"identity_id": identity}),
        Err(error) => failure(store_error(&error)),
    }
}

/// Python's `list_identities`: the session reference resolves first, then the channel by
/// name; the session filter applies to the channel's identities.
async fn list_identities(pool: &Pool, context: &ToolContext, args: ListIdentitiesArgs) -> Value {
    let session_id = match args.session_id.as_deref() {
        None => None,
        Some(reference) => match resolve_session(pool, reference, context).await {
            Ok(id) => Some(id),
            Err(refusal) => return refusal,
        },
    };
    // Python's `if channel:` reads an empty name as no filter.
    let channel_id = match args.channel.as_deref().filter(|name| !name.is_empty()) {
        None => None,
        Some(name) => match store::channel_id_by_name(pool, name).await {
            Ok(Some(id)) => Some(id),
            Ok(None) => return failure(format!("Channel '{name}' not found")),
            Err(error) => return failure(store_error(&error)),
        },
    };
    match store::list_identities(pool, channel_id).await {
        Ok(identities) => json!({
            "identities": identities
                .iter()
                .filter(|identity| session_id.is_none() || identity.session_id == session_id)
                .map(|identity| json!({
                    "id": identity.id.to_string(),
                    "channel_id": identity.channel_id.to_string(),
                    "external_user_id": identity.external_user_id,
                    "external_username": identity.external_username,
                    "session_id": identity.session_id.map(|id| id.to_string()),
                }))
                .collect::<Vec<_>>(),
        }),
        Err(error) => failure(store_error(&error)),
    }
}

/// Python's `unlink_identity`: clears the identity's session; an id no row has still
/// succeeds, as Python's `UPDATE` does.
async fn unlink_identity(pool: &Pool, args: UnlinkIdentityArgs) -> Value {
    match store::set_identity_session(pool, &args.identity_id, None).await {
        Ok(()) => json!({}),
        Err(error) => failure(store_error(&error)),
    }
}

/// Python's `get_messages`: the session reference resolves first, then the channel by name,
/// then the filtered page, newest first. A refusal is Python's dict; a success carries only
/// `messages`, as Python's registry strips `success: true`.
async fn get_messages(pool: &Pool, context: &ToolContext, args: GetMessagesArgs) -> Value {
    let session_id = match args.session_id.as_deref() {
        None => None,
        Some(reference) => match resolve_session(pool, reference, context).await {
            Ok(id) => Some(id),
            Err(refusal) => return refusal,
        },
    };
    // Python's `if channel:` reads an empty name as no filter.
    let channel_id = match args.channel.as_deref().filter(|name| !name.is_empty()) {
        None => None,
        Some(name) => match store::channel_id_by_name(pool, name).await {
            Ok(Some(id)) => Some(id),
            Ok(None) => return failure(format!("Channel '{name}' not found")),
            Err(error) => return failure(store_error(&error)),
        },
    };
    let query = MessageQuery {
        channel_id,
        session_id,
        direction: args.direction,
        limit: args.limit,
        offset: 0,
    };
    match store::list_messages(pool, &query).await {
        Ok(messages) => json!({
            "messages": messages
                .iter()
                .map(|message| json!({
                    "id": message.id.to_string(),
                    "channel_id": message.channel_id.to_string(),
                    "direction": message.direction.as_str(),
                    "content": message.content,
                    "created_at": message.python_created_at(),
                    "session_id": message.session_id.map(|id| id.to_string()),
                }))
                .collect::<Vec<_>>(),
        }),
        Err(error) => failure(store_error(&error)),
    }
}

/// The session `reference` names in the call's project, or Python's answer when it names
/// none: a `ValueError` refusal with its text, or a failing query's text alone.
async fn resolve_session(
    pool: &Pool,
    reference: &str,
    context: &ToolContext,
) -> Result<Uuid, Value> {
    let client = pool
        .get()
        .await
        .map_err(|error| failure(error.to_string()))?;
    let resolved = resolve_reference(&client, reference, context.project_id.as_deref()).await;
    match resolved {
        Ok(id) => Uuid::parse_str(&id).map_err(|error| failure(error.to_string())),
        Err(SessionRefError::Query(error)) => Err(failure(query_error(&error))),
        Err(refusal) => Err(json!({
            "success": false,
            "error": refusal.to_string(),
            "error_type": "ValueError",
        })),
    }
}

fn failure(error: String) -> Value {
    json!({"success": false, "error": error})
}

/// A store failure as Python's `str(e)` reads the driver error: the server's message.
fn store_error(error: &StoreError) -> String {
    match error {
        StoreError::Read(error) | StoreError::Transaction(TransactionError::Server(error)) => {
            query_error(error)
        }
        other => other.to_string(),
    }
}

fn query_error(error: &tokio_postgres::Error) -> String {
    error
        .as_db_error()
        .map_or_else(|| error.to_string(), |db| db.message().to_owned())
}

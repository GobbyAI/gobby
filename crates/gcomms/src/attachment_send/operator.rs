//! The operator gate of `send_operator_attachment`: Python's `operator_destination`
//! (`src/gobby/mcp_proxy/tools/communications.py`) and the manager's
//! `resolve_operator_conversation` (`src/gobby/communications/manager.py`).
//!
//! The grant comes only from the caller's installed agent definition (the project row shadows
//! the global one), named by the caller's `_agent_type` session variable, never from a tool
//! argument. The destination comes only from the enrolled operator's recorded Telegram DM on
//! the project's one project-bound Telegram channel; the tool takes no destination.
//!
//! Every lookup goes through [`OperatorDirectory`], so this crate reads no agent definition
//! store itself. A failed lookup answers the fixed [`DIRECTORY_UNAVAILABLE`] text.
//!
//! Daemon-run execution (Python's `is_daemon_execution()`) is refused with
//! [`DAEMON_RUN_REFUSED`] before any lookup until the status-report pair ports the report
//! capture and acknowledgement it needs.

use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::inbound_access::allowed_senders;
use crate::model::ChannelConfig;

/// Python's refusal of a call with no registered calling session.
pub const REGISTERED_CALLER_REQUIRED: &str = "Operator messaging requires a registered caller";

/// Python's refusal of a caller with no enabled installed definition.
pub const NOT_PERMITTED: &str = "Caller is not permitted to message the operator";

/// Python's refusal of a caller without the grant, or of another channel than the permitted
/// one.
pub const NOT_PERMITTED_ON_CHANNEL: &str =
    "Caller is not permitted to message the operator on this channel";

/// Python's refusal when the caller's project has no single project-bound Telegram channel.
pub const ONE_PROJECT_CHANNEL_REQUIRED: &str =
    "Operator messaging requires exactly one project-bound Telegram channel";

/// `resolve_operator_conversation`: the permitted channel is not an active Telegram channel.
pub const ACTIVE_TELEGRAM_REQUIRED: &str = "An active Telegram channel is required";

/// `resolve_operator_conversation`: `allow_from` names no single operator.
pub const ONE_ENROLLED_OPERATOR_REQUIRED: &str =
    "Telegram must have exactly one enrolled operator in allow_from";

/// `resolve_operator_conversation`: the operator has no identity on the channel.
pub const NO_LINKED_IDENTITY: &str =
    "Operator has no linked Telegram identity; send /start to the bot";

/// `resolve_operator_conversation`: the identity records no positive decimal DM chat id.
pub const NO_RECORDED_DM: &str = "Operator has no recorded Telegram DM; send /start to the bot";

/// The refusal of a daemon-run operator attachment, until the status-report pair lands.
pub const DAEMON_RUN_REFUSED: &str =
    "Operator attachments from daemon-run execution are not supported yet";

/// The answer to a gate whose lookup failed. Fixed text: a store error's own text can carry
/// driver detail, so it is never answered.
pub const DIRECTORY_UNAVAILABLE: &str = "Operator messaging lookup is unavailable";

/// Python's refusal of a channel change by a definition without `communications_admin`.
pub const NOT_CHANNEL_ADMIN: &str = "Caller is not permitted to administer communication channels";

/// The installed agent definition the caller's `_agent_type` names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InstalledAgent {
    /// The definition row's `enabled`.
    pub enabled: bool,
    /// The validated body's `operator_messaging`.
    pub operator_messaging: bool,
    /// The validated body's `communications_admin`.
    pub communications_admin: bool,
}

/// A failed directory lookup. It carries nothing, so no store text can reach an answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirectoryError;

/// A directory lookup call.
pub type DirectoryCall<'a, T> = BoxFut<'a, Result<T, DirectoryError>>;

/// The enrolled operator's linked identity and stored conversation data.
pub struct OperatorIdentity {
    pub id: Uuid,
    pub metadata: Map<String, Value>,
}

/// The lookups the operator gate makes. Nothing in this crate implements it; the daemon binds
/// one over the hub and the installed definitions.
pub trait OperatorDirectory: Send + Sync {
    /// The project of the session row `session_id`, or `None` when no row has the id.
    fn caller_project<'a>(&'a self, session_id: &'a str) -> DirectoryCall<'a, Option<String>>;

    /// The session's `_agent_type` variable as stored, or `None` when it has none.
    fn agent_type<'a>(&'a self, session_id: &'a str) -> DirectoryCall<'a, Option<Value>>;

    /// The installed agent definition `name` in `project_id`, the project row shadowing the
    /// global one (Python's `AgentDefinitionManager.get_by_name`).
    fn installed_agent<'a>(
        &'a self,
        name: &'a str,
        project_id: &'a str,
    ) -> DirectoryCall<'a, Option<InstalledAgent>>;

    /// Every configured channel (Python's `communications_manager.list_channels()`).
    fn channels<'a>(&'a self) -> DirectoryCall<'a, Vec<ChannelConfig>>;

    /// The active channel the manager holds under `name` (Python's `_channel_by_name`).
    fn active_channel<'a>(&'a self, name: &'a str) -> DirectoryCall<'a, Option<ChannelConfig>>;

    /// The linked identity and its metadata on the selected channel.
    fn identity<'a>(
        &'a self,
        channel_id: Uuid,
        external_user_id: &'a str,
    ) -> DirectoryCall<'a, Option<OperatorIdentity>>;

    /// The active session attached to a conversation, when one exists.
    fn attached_session<'a>(
        &'a self,
        _channel_id: Uuid,
        _conversation_id: &'a str,
    ) -> DirectoryCall<'a, Option<Uuid>> {
        Box::pin(async { Ok(None) })
    }
}

/// Python's `installed_caller`: the project of the registered `caller` and its enabled
/// installed agent definition, or the refusal's text.
async fn installed_caller(
    directory: &dyn OperatorDirectory,
    caller: Option<&str>,
) -> Result<(String, InstalledAgent), String> {
    let refuse = |text: &str| Err(text.to_owned());
    let unavailable = |_: DirectoryError| DIRECTORY_UNAVAILABLE.to_owned();
    let Some(caller) = caller.filter(|caller| !caller.is_empty()) else {
        return refuse(REGISTERED_CALLER_REQUIRED);
    };
    let Some(project) = directory
        .caller_project(caller)
        .await
        .map_err(unavailable)?
    else {
        return refuse(REGISTERED_CALLER_REQUIRED);
    };
    let agent_type = directory.agent_type(caller).await.map_err(unavailable)?;
    let Some(name) = agent_type
        .as_ref()
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
    else {
        return refuse(NOT_PERMITTED);
    };
    let installed = directory
        .installed_agent(name, &project)
        .await
        .map_err(unavailable)?;
    let Some(installed) = installed.filter(|installed| installed.enabled) else {
        return refuse(NOT_PERMITTED);
    };
    Ok((project, installed))
}

/// Python's `require_channel_admin`: refuses a caller whose installed agent definition does
/// not grant `communications_admin`. A daemon-run step passes by the grant of its session.
pub async fn require_channel_admin(
    directory: &dyn OperatorDirectory,
    caller: Option<&str>,
) -> Result<(), String> {
    let (_, installed) = installed_caller(directory, caller).await?;
    if !installed.communications_admin {
        return Err(NOT_CHANNEL_ADMIN.to_owned());
    }
    Ok(())
}

/// Python's `operator_destination(channel, caller)` for a caller that is not daemon-run: the
/// enrolled operator's DM chat id (without `dm:`), or the refusal's text.
pub async fn operator_destination(
    directory: &dyn OperatorDirectory,
    caller: Option<&str>,
    channel: &str,
) -> Result<String, String> {
    let (project, installed) = installed_caller(directory, caller).await?;
    if !installed.operator_messaging {
        return Err(NOT_PERMITTED_ON_CHANNEL.to_owned());
    }

    let permitted = operator_channel(directory, &project, channel).await?;
    Ok(operator_conversation(directory, &permitted.name)
        .await?
        .chat_id)
}

/// Find the one enabled Telegram channel configured for the project after checking the grant.
pub async fn operator_channel(
    directory: &dyn OperatorDirectory,
    project: &str,
    channel: &str,
) -> Result<ChannelConfig, String> {
    let channels = directory
        .channels()
        .await
        .map_err(|_| DIRECTORY_UNAVAILABLE.to_owned())?;
    let mut permitted = channels.into_iter().filter(|configured| {
        configured.enabled
            && configured.channel_type == "telegram"
            && configured
                .config_json
                .get("operator_project_id")
                .and_then(Value::as_str)
                == Some(project)
    });
    let (Some(permitted), None) = (permitted.next(), permitted.next()) else {
        return Err(ONE_PROJECT_CHANNEL_REQUIRED.to_owned());
    };
    if channel != permitted.name {
        return Err(NOT_PERMITTED_ON_CHANNEL.to_owned());
    }
    Ok(permitted)
}

/// The recorded DM of an active Telegram channel's enrolled operator.
pub struct OperatorConversation {
    pub channel: ChannelConfig,
    pub identity_id: Uuid,
    pub chat_id: String,
}

/// Discover the enrolled operator's DM. Sending callers check their grant first.
pub async fn operator_conversation(
    directory: &dyn OperatorDirectory,
    channel: &str,
) -> Result<OperatorConversation, String> {
    let unavailable = |_: DirectoryError| DIRECTORY_UNAVAILABLE.to_owned();
    let active = directory
        .active_channel(channel)
        .await
        .map_err(unavailable)?
        .filter(|active| active.channel_type == "telegram")
        .ok_or_else(|| ACTIVE_TELEGRAM_REQUIRED.to_owned())?;
    let senders = allowed_senders(&active.config_json);
    let mut senders = senders.iter();
    let (Some(sender), None) = (senders.next(), senders.next()) else {
        return Err(ONE_ENROLLED_OPERATOR_REQUIRED.to_owned());
    };
    let identity = directory
        .identity(active.id, sender)
        .await
        .map_err(unavailable)?
        .ok_or_else(|| NO_LINKED_IDENTITY.to_owned())?;
    let chat_id = recorded_dm(&identity.metadata).ok_or_else(|| NO_RECORDED_DM.to_owned())?;
    Ok(OperatorConversation {
        channel: active,
        identity_id: identity.id,
        chat_id,
    })
}

/// The DM chat id (without `dm:`) an identity's metadata records, if it is a positive decimal.
pub fn recorded_dm(metadata: &Map<String, Value>) -> Option<String> {
    let chat_id = match metadata.get("telegram_dm_conversation_id") {
        Some(Value::Null) | None => metadata
            .get("conversation_reference")
            .and_then(Value::as_object)
            .and_then(|reference| reference.get("conversation_id")),
        recorded => recorded,
    };
    chat_id
        .and_then(Value::as_str)
        .filter(|chat_id| positive_decimal(chat_id))
        .map(str::to_owned)
}

/// Python's `chat_id.isascii() and chat_id.isdecimal() and int(chat_id) > 0`.
fn positive_decimal(text: &str) -> bool {
    !text.is_empty()
        && text.bytes().all(|byte| byte.is_ascii_digit())
        && text.bytes().any(|byte| byte != b'0')
}

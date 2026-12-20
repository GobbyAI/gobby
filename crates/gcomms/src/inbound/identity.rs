use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::{HubInboundSink, InboundIdentity};
use crate::adapter::InboundMessage;
use crate::model::{ChannelConfig, CommsIdentity};
use crate::polling::SinkError;
use crate::telegram_actions::LIVE_SESSION_STATUSES;

const AUTO_CREATE_SESSIONS: &str = "communications.auto_create_sessions";

impl HubInboundSink {
    pub(super) async fn session_is_live(&self, session: Uuid) -> Result<bool, SinkError> {
        Ok(self
            .comms
            .session(session)
            .await?
            .is_some_and(|session| LIVE_SESSION_STATUSES.contains(&session.status.as_str())))
    }

    pub(super) async fn resolve_identity(
        &self,
        channel: &ChannelConfig,
        message: &InboundMessage,
        conversation: Option<&str>,
        operator_dm: bool,
    ) -> Result<(Option<Uuid>, Option<Uuid>), SinkError> {
        let Some(sender) = message
            .sender
            .as_ref()
            .filter(|sender| !sender.platform_user_id.is_empty())
        else {
            return Ok((None, None));
        };
        let user = sender.platform_user_id.as_str();
        let existing = self.comms.identity(channel.id, user).await?;
        let linked = existing
            .as_ref()
            .and_then(|identity| identity.identity.session_id);
        let mut session = None;
        if conversation.is_none()
            && let Some(linked) = linked
            && self.session_is_live(linked).await?
        {
            session = Some(linked);
        }
        let auto_create = self
            .config
            .borrow()
            .active_values
            .get(AUTO_CREATE_SESSIONS)
            .and_then(Value::as_bool)
            .unwrap_or(true);
        if session.is_none() && !operator_dm && auto_create {
            let key = format!("comms:{}:{}", channel.id, conversation.unwrap_or(user));
            session = Some(self.comms.register_session(&key).await?);
        }
        let username = message
            .metadata
            .get("external_username")
            .and_then(Value::as_str)
            .or(sender.display_name.as_deref())
            .filter(|username| !username.is_empty());
        let mut metadata = Map::new();
        if channel.channel_type == "telegram"
            && message
                .metadata
                .get("conversation_type")
                .and_then(Value::as_str)
                == Some("private")
            && !message.platform_destination.is_empty()
        {
            metadata.insert(
                "telegram_dm_conversation_id".into(),
                json!(message.platform_destination),
            );
        }
        if let Some(reference) = message.metadata.get("conversation_reference") {
            metadata.insert("conversation_reference".into(), reference.clone());
        }
        let link_session = conversation.is_none();
        if let Some(current) = &existing
            && (!link_session || session == linked)
            && username
                .is_none_or(|name| current.identity.external_username.as_deref() == Some(name))
            && metadata
                .iter()
                .all(|(key, value)| current.metadata.get(key) == Some(value))
        {
            return Ok((Some(current.identity.id), session));
        }
        let identity = self
            .comms
            .upsert_identity(
                InboundIdentity {
                    identity: CommsIdentity {
                        id: existing.map_or_else(Uuid::new_v4, |current| current.identity.id),
                        channel_id: channel.id,
                        external_user_id: user.to_owned(),
                        external_username: username.map(str::to_owned),
                        session_id: session,
                    },
                    metadata,
                },
                link_session,
            )
            .await?;
        Ok((Some(identity), session))
    }
}

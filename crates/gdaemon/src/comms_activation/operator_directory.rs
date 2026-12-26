//! The shared operator directory for native message, attachment and conversation tools.

use std::sync::Arc;

use gobby_comms::attachment_send::operator::{
    DirectoryCall, DirectoryError, InstalledAgent, OperatorDirectory, OperatorIdentity,
};
use gobby_comms::attachments::ConversationBindings;
use gobby_comms::model::ChannelConfig;
use gobby_comms::runtime::ActiveChannels;
use gobby_comms::store;
use gobby_core::postgres_pool::Pool;
use gobby_templates::read_effective_agent_definition;
use serde_json::Value;
use uuid::Uuid;

/// Reads the installed definitions and the native runtime's active conversations.
pub struct NativeOperatorDirectory {
    pool: Arc<Pool>,
    channels: Arc<dyn ActiveChannels>,
    bindings: Arc<ConversationBindings>,
}

impl NativeOperatorDirectory {
    pub fn new(
        pool: Arc<Pool>,
        channels: Arc<dyn ActiveChannels>,
        bindings: Arc<ConversationBindings>,
    ) -> Self {
        Self {
            pool,
            channels,
            bindings,
        }
    }
}

impl OperatorDirectory for NativeOperatorDirectory {
    fn caller_project<'a>(&'a self, session_id: &'a str) -> DirectoryCall<'a, Option<String>> {
        Box::pin(async move {
            let Ok(session_id) = session_id.parse::<Uuid>() else {
                return Ok(None);
            };
            let client = self.pool.get().await.map_err(|_| DirectoryError)?;
            let row = client
                .query_opt(
                    "SELECT project_id FROM sessions WHERE id = $1",
                    &[&session_id],
                )
                .await
                .map_err(|_| DirectoryError)?;
            let project: Option<Uuid> = row
                .map(|row| row.try_get(0))
                .transpose()
                .map_err(|_| DirectoryError)?
                .flatten();
            Ok(project.map(|project| project.to_string()))
        })
    }

    fn agent_type<'a>(&'a self, session_id: &'a str) -> DirectoryCall<'a, Option<Value>> {
        Box::pin(async move {
            let Ok(session_id) = session_id.parse::<Uuid>() else {
                return Ok(None);
            };
            let client = self.pool.get().await.map_err(|_| DirectoryError)?;
            let row = client
                .query_opt(
                    "SELECT variables -> '_agent_type' FROM session_variables WHERE session_id = $1",
                    &[&session_id],
                )
                .await
                .map_err(|_| DirectoryError)?;
            Ok(row
                .map(|row| row.try_get(0))
                .transpose()
                .map_err(|_| DirectoryError)?
                .flatten())
        })
    }

    fn installed_agent<'a>(
        &'a self,
        name: &'a str,
        project_id: &'a str,
    ) -> DirectoryCall<'a, Option<InstalledAgent>> {
        Box::pin(async move {
            let definition = read_effective_agent_definition(&self.pool, name, project_id)
                .await
                .map_err(|_| DirectoryError)?;
            Ok(definition.map(|definition| InstalledAgent {
                enabled: definition.enabled,
                operator_messaging: definition
                    .body
                    .get("operator_messaging")
                    .and_then(Value::as_bool)
                    == Some(true),
            }))
        })
    }

    fn channels(&self) -> DirectoryCall<'_, Vec<ChannelConfig>> {
        Box::pin(async {
            store::list_channels(&self.pool, false)
                .await
                .map_err(|_| DirectoryError)
        })
    }

    fn active_channel<'a>(&'a self, name: &'a str) -> DirectoryCall<'a, Option<ChannelConfig>> {
        Box::pin(async move {
            Ok(self
                .channels
                .active_channel(name)
                .map(|channel| channel.config))
        })
    }

    fn identity<'a>(
        &'a self,
        channel_id: Uuid,
        external_user_id: &'a str,
    ) -> DirectoryCall<'a, Option<OperatorIdentity>> {
        Box::pin(async move {
            store::operator_identity(&self.pool, channel_id, external_user_id)
                .await
                .map_err(|_| DirectoryError)
        })
    }

    fn attached_session<'a>(
        &'a self,
        channel_id: Uuid,
        conversation_id: &'a str,
    ) -> DirectoryCall<'a, Option<Uuid>> {
        Box::pin(async move {
            self.bindings
                .attached_session(channel_id, conversation_id)
                .await
                .map_err(|_| DirectoryError)
        })
    }
}

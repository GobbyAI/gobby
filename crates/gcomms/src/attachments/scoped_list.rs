//! Read-only conversation binding projections.

use uuid::Uuid;

use super::{
    BindingError, ConversationAttachment, ConversationBindings, RawBinding, is_live, owns_channel,
};

impl ConversationBindings {
    /// Every live holder whose channel row exists, in binding order.
    pub async fn list_conversation_attachments(
        &self,
    ) -> Result<Vec<ConversationAttachment>, BindingError> {
        self.list_bindings(None).await
    }

    pub(super) async fn list_for_project(
        &self,
        project: Uuid,
    ) -> Result<Vec<ConversationAttachment>, BindingError> {
        self.list_bindings(Some(project)).await
    }

    async fn list_bindings(
        &self,
        project: Option<Uuid>,
    ) -> Result<Vec<ConversationAttachment>, BindingError> {
        let mut attachments = Vec::new();
        for binding in self.raw_bindings() {
            let Some(session) = self.comms.session(binding.session_id).await? else {
                continue;
            };
            if !is_live(&session)
                || project.is_some_and(|id| session.project_id != Some(id))
                || self.raw_holder(binding.channel_id, &binding.conversation_id)
                    != Some(binding.session_id)
            {
                continue;
            }
            if let Some(channel) = self.comms.channel(binding.channel_id).await? {
                if project.is_some() && !owns_channel(&channel, &session) {
                    continue;
                }
                attachments.push(ConversationAttachment {
                    channel: channel.name,
                    conversation_id: binding.conversation_id,
                    session_id: binding.session_id,
                });
            }
        }
        Ok(attachments)
    }

    /// The conversation on the channel that `session_id` holds live, if any.
    pub async fn attached_destination(
        &self,
        channel_id: Uuid,
        session_id: Uuid,
    ) -> Result<Option<String>, BindingError> {
        for binding in self.raw_bindings() {
            if binding.channel_id != channel_id || binding.session_id != session_id {
                continue;
            }
            let live = self
                .attached_session(channel_id, &binding.conversation_id)
                .await?;
            if live == Some(session_id) {
                return Ok(Some(binding.conversation_id));
            }
        }
        Ok(None)
    }

    /// The raw holder of the conversation, live or stale.
    pub fn raw_holder(&self, channel_id: Uuid, conversation_id: &str) -> Option<Uuid> {
        let state = self.state();
        state
            .position(channel_id, conversation_id)
            .map(|index| state.holders[index].1.session_id)
    }

    /// A snapshot of every raw holder in binding order.
    pub fn raw_bindings(&self) -> Vec<RawBinding> {
        let state = self.state();
        state
            .holders
            .iter()
            .map(|(key, holder)| RawBinding {
                channel_id: key.channel_id,
                conversation_id: key.conversation_id.clone(),
                session_id: holder.session_id,
                managed: state.managed.contains(key),
            })
            .collect()
    }
}

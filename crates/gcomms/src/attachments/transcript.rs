use super::{
    BindingError, BindingKey, ConversationBindings, Refusal, TELEGRAM, attachable, managed_kind,
    owns_channel,
};
use crate::model::ChannelConfig;
use std::sync::Arc;
use tokio::sync::OwnedMutexGuard;
use uuid::Uuid;

/// The stored route and the identity of one installation of its holder.
pub struct TranscriptBinding {
    pub channel: ChannelConfig,
    pub destination: String,
    pub thread: Option<String>,
    key: BindingKey,
    stamp: Arc<()>,
}

impl TranscriptBinding {
    pub fn same_installation(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.stamp, &other.stamp)
    }
}

/// Orders reservation and admission against managed attachment mutations.
pub struct TranscriptBindingGuard<'a> {
    bindings: &'a ConversationBindings,
    _gate: OwnedMutexGuard<()>,
}

impl ConversationBindings {
    pub async fn transcript_gate(&self) -> TranscriptBindingGuard<'_> {
        TranscriptBindingGuard {
            bindings: self,
            _gate: Arc::clone(&self.gate).lock_owned().await,
        }
    }
}

impl TranscriptBindingGuard<'_> {
    /// The eligible attachment, including when its channel generation is offline.
    pub async fn resolve(
        &self,
        session_id: Uuid,
    ) -> Result<Option<TranscriptBinding>, BindingError> {
        let candidates: Vec<_> = self
            .bindings
            .state()
            .holders
            .iter()
            .filter(|(_, holder)| holder.session_id == session_id)
            .map(|(key, holder)| (key.clone(), Arc::clone(&holder.stamp)))
            .collect();
        if candidates.is_empty() {
            return Ok(None);
        }
        let Ok(session) = attachable(self.bindings.comms.session(session_id).await?) else {
            return Ok(None);
        };
        let mut denied_project = false;
        for (key, stamp) in candidates {
            let Some(channel) = self.bindings.comms.channel(key.channel_id).await? else {
                continue;
            };
            if channel.channel_type != TELEGRAM || managed_kind(&key.conversation_id).is_err() {
                continue;
            }
            let Some((_, address)) = key.conversation_id.split_once(':') else {
                continue;
            };
            let (destination, thread) = address
                .split_once(':')
                .map_or((address, None), |(chat, thread)| {
                    (chat, Some(thread.to_owned()))
                });
            let binding = TranscriptBinding {
                channel,
                destination: destination.to_owned(),
                thread,
                key,
                stamp,
            };
            if self.if_current(&binding, || ()).is_some() {
                if owns_channel(&binding.channel, &session) {
                    return Ok(Some(binding));
                }
                denied_project = true;
            }
        }
        if denied_project {
            return Err(Refusal::ProjectOwnership.into());
        }
        Ok(None)
    }

    /// Checks ungated in-memory removals and performs a synchronous admission under the lock.
    pub fn if_current<T>(
        &self,
        binding: &TranscriptBinding,
        apply: impl FnOnce() -> T,
    ) -> Option<T> {
        let state = self.bindings.state();
        let index = state.position(binding.key.channel_id, &binding.key.conversation_id)?;
        Arc::ptr_eq(&state.holders[index].1.stamp, &binding.stamp).then(apply)
    }
}

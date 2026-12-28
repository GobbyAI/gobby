use std::sync::Arc;

use gobby_comms::answer_ledger::HubAnswerLedger;
use gobby_comms::decision_store::HubDecisionStore;
use gobby_comms::inbound::{InboundCall, InboundComms};
use gobby_comms::model::{ChannelConfig, CommsMessage};
use gobby_comms::polling::SinkError;
use gobby_comms::telegram_decisions::{
    DecisionContext, DecisionLocks, Responder, accept_decision_callback, settle_decision_callback,
};
use gobby_comms::telegram_press::Press;
use gobby_core::hub_identity::system_session_id;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use uuid::Uuid;

use super::{TELEGRAM, TelegramComms, TelegramPublisher};

impl TelegramComms {
    pub(in crate::comms_activation) fn settle_callback<'a>(
        &'a self,
        actions: &'a dyn InboundComms,
        channel: &'a ChannelConfig,
        message: &'a mut CommsMessage,
    ) -> InboundCall<'a, bool> {
        let Some(context) = self
            .context
            .as_ref()
            .filter(|_| channel.channel_type == TELEGRAM)
        else {
            return actions.settle_callback(channel, message);
        };
        let Some(publisher) = self.publisher.pin(channel.id) else {
            return Box::pin(async { Ok(false) });
        };
        Box::pin(async move {
            Ok(settle_decision_callback(context, channel, Some(&publisher), message).await?)
        })
    }

    pub(in crate::comms_activation) fn accept_callback<'a>(
        &'a self,
        actions: &'a dyn InboundComms,
        channel: &'a ChannelConfig,
        message: &'a mut CommsMessage,
    ) -> InboundCall<'a, Option<CommsMessage>> {
        let Some(context) = self
            .context
            .as_ref()
            .filter(|_| channel.channel_type == TELEGRAM)
        else {
            return actions.accept_callback(channel, message);
        };
        let Some(publisher) = self.publisher.pin(channel.id) else {
            return Box::pin(async { Ok(None) });
        };
        Box::pin(
            async move { Ok(accept_decision_callback(context, Some(&publisher), message).await?) },
        )
    }

    /// Settles a press for the native owner. One that names no stored decision is refused, as
    /// is every press while no chat stands behind the comms sessions.
    pub(in crate::comms_activation) async fn settle_press(
        &self,
        channel: &ChannelConfig,
        message: &mut CommsMessage,
    ) -> Result<bool, SinkError> {
        let Some((context, publisher)) = self.press_scope(channel) else {
            return Ok(false);
        };
        let settled = settle_decision_callback(context, channel, Some(&publisher), message).await?;
        Ok(settled && message.metadata_json["callback_decision_id"].is_string())
    }

    /// Stores a settled press's answer, or what its Retry or stale button calls for. The
    /// presser is checked again in each transaction that writes.
    pub(in crate::comms_activation) async fn accept_press(
        &self,
        channel: &ChannelConfig,
        message: &mut CommsMessage,
    ) -> Result<Option<CommsMessage>, SinkError> {
        let Some((context, publisher)) = self.press_scope(channel) else {
            return Ok(None);
        };
        let metadata = &message.metadata_json;
        let text = |key: &str| metadata[key].as_str().map(str::to_owned);
        let (Some(decision), Some(sender_id), Some(chat_id)) = (
            text("callback_decision_id").and_then(|id| id.parse().ok()),
            text("external_user_id"),
            text("chat_id"),
        ) else {
            return Ok(None);
        };
        let press = Press {
            channel_id: channel.id,
            decision_id: decision,
            sender_id,
            chat_id,
            in_topic: message.platform_thread_id.is_some(),
        };
        let (pool, machine) = (&publisher.pool, publisher.machine_id);
        let store = HubDecisionStore::new(Arc::clone(pool), system_session_id(machine));
        let answers = HubAnswerLedger::new(Arc::clone(pool), machine);
        let context = DecisionContext {
            store: Arc::new(store.for_press(press.clone())),
            answers: Arc::new(answers.for_press(press)),
            ..context.clone()
        };
        Ok(accept_decision_callback(&context, Some(&publisher), message).await?)
    }

    fn press_scope(
        &self,
        channel: &ChannelConfig,
    ) -> Option<(&DecisionContext, TelegramPublisher)> {
        let context = self.context.as_ref()?;
        Some((context, self.publisher.pin(channel.id)?))
    }
}

/// The native owner's decisions.
pub(in crate::comms_activation) fn native_context(
    pool: &Arc<Pool>,
    machine: Uuid,
    locks: Arc<DecisionLocks>,
) -> DecisionContext {
    let store = HubDecisionStore::new(Arc::clone(pool), system_session_id(machine));
    DecisionContext {
        store: Arc::new(store),
        answers: Arc::new(HubAnswerLedger::new(Arc::clone(pool), machine)),
        responder: Arc::new(Owed),
        locks,
    }
}

/// Leaves an answer pending in the ledger, where the chat responder finds it once it holds the
/// lease. The composition puts that responder in its place for every context that takes answers.
struct Owed;

impl Responder for Owed {
    fn handle_message(&self, _: CommsMessage) -> BoxFut<'_, ()> {
        Box::pin(async {})
    }
}

impl TelegramPublisher {
    fn pin(&self, id: Uuid) -> Option<Self> {
        Some(Self {
            pinned: Some(self.select(id)?),
            ..self.clone()
        })
    }
}

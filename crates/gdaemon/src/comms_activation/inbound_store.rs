//! Hub storage for the dormant communications owner.

use std::sync::{Arc, Mutex, PoisonError};

use gobby_comms::inbound::files::StoredInboundAttachment;
use gobby_comms::inbound::{
    AppliedQuestion, InboundCall, InboundComms, InboundIdentity, OperatorQuestionClaim,
    OperatorQuestionFeedback, OperatorTarget, QuestionRoute, insert_with_attachments,
};
use gobby_comms::model::{ChannelConfig, CommsMessage, Direction};
use gobby_comms::store::{self, StoreError};
use gobby_comms::telegram_actions::{
    ActionSession, OperatorConversation, TelegramActionController,
};
use gobby_comms::telegram_questions::TelegramQuestionController;
use gobby_comms::threads::ThreadMap;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use uuid::Uuid;

use super::native_actions::{NativeActions, action_session};
use super::operator_io::{NativeOperator, is_agent_command, is_agent_menu};
use super::telegram::TelegramComms;

/// The native owner has no question controller, so a stored answer stays pending.
const NO_QUESTIONS: &str = "native question answers are unavailable";

/// Who answers the calls the store does not answer itself.
pub(super) enum Answers {
    Supplied(Arc<dyn InboundComms>),
    Native {
        actions: Arc<NativeActions>,
        controller: TelegramActionController,
        questions: Arc<TelegramQuestionController>,
    },
}

impl Answers {
    pub(super) fn native(actions: NativeActions, telegram: Arc<TelegramComms>) -> Self {
        let actions = Arc::new(actions);
        let controller = TelegramActionController::new(actions.clone(), actions.sender());
        Self::Native {
            actions,
            controller,
            questions: Arc::new(TelegramQuestionController::new(telegram)),
        }
    }
}

/// Persistence uses the daemon's hub and machine. Action ports retain their policy.
pub(super) struct HubInboundStore {
    pool: Arc<Pool>,
    machine_id: Uuid,
    answers: Answers,
    telegram: Arc<TelegramComms>,
    operator: Arc<NativeOperator>,
    threads: Arc<Mutex<ThreadMap>>,
}

impl HubInboundStore {
    pub(super) fn new(
        pool: Arc<Pool>,
        machine_id: Uuid,
        answers: Answers,
        telegram: Arc<TelegramComms>,
        operator: Arc<NativeOperator>,
        threads: Arc<Mutex<ThreadMap>>,
    ) -> Self {
        Self {
            pool,
            machine_id,
            answers,
            telegram,
            operator,
            threads,
        }
    }

    /// The caller-supplied actions; `None` when the daemon answers natively.
    fn supplied(&self) -> Option<&dyn InboundComms> {
        match &self.answers {
            Answers::Supplied(actions) => Some(actions.as_ref()),
            Answers::Native { .. } => None,
        }
    }

    /// The controller of the native owner's questions; `None` for supplied actions.
    pub(super) fn questions(&self) -> Option<Arc<TelegramQuestionController>> {
        match &self.answers {
            Answers::Supplied(_) => None,
            Answers::Native { questions, .. } => Some(Arc::clone(questions)),
        }
    }

    pub(super) fn platform_thread(&self, channel: Uuid, session: Uuid) -> Option<String> {
        self.threads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(channel, &session.to_string())
            .map(str::to_owned)
    }
}

impl InboundComms for HubInboundStore {
    fn channel<'a>(&'a self, name: &'a str) -> InboundCall<'a, Option<ChannelConfig>> {
        Box::pin(async move { Ok(store::channel_by_name(&self.pool, name).await?) })
    }

    fn bind_first_sender<'a>(&'a self, channel: Uuid, sender: &'a str) -> InboundCall<'a, ()> {
        Box::pin(async move { Ok(store::bind_first_sender(&self.pool, channel, sender).await?) })
    }

    fn message_by_key<'a>(
        &'a self,
        channel: Uuid,
        destination: &'a str,
        platform_message_id: &'a str,
    ) -> InboundCall<'a, Option<CommsMessage>> {
        Box::pin(async move {
            Ok(store::message_by_delivery_key(
                &self.pool,
                channel,
                destination,
                platform_message_id,
            )
            .await?)
        })
    }

    fn outbound_reply<'a>(
        &'a self,
        channel_name: &'a str,
        destination: &'a str,
        platform_message_id: &'a str,
    ) -> InboundCall<'a, Option<CommsMessage>> {
        Box::pin(async move {
            Ok(store::message_by_platform_id(
                &self.pool,
                channel_name,
                platform_message_id,
                Some(destination),
                Some(Direction::Outbound),
            )
            .await?)
        })
    }

    fn identity<'a>(
        &'a self,
        channel: Uuid,
        sender: &'a str,
    ) -> InboundCall<'a, Option<InboundIdentity>> {
        Box::pin(async move { Ok(store::inbound_identity(&self.pool, channel, sender).await?) })
    }

    fn upsert_identity(
        &self,
        identity: InboundIdentity,
        link_session: bool,
    ) -> InboundCall<'_, Uuid> {
        Box::pin(async move {
            Ok(store::upsert_inbound_identity(&self.pool, identity, link_session).await?)
        })
    }

    fn session(&self, id: Uuid) -> InboundCall<'_, Option<ActionSession>> {
        Box::pin(async move { Ok(action_session(&self.pool, self.machine_id, id).await?) })
    }

    fn register_session<'a>(&'a self, external_id: &'a str) -> InboundCall<'a, Uuid> {
        match self.supplied() {
            Some(actions) => actions.register_session(external_id),
            None => Box::pin(async { Err("comms session registration is unavailable".into()) }),
        }
    }

    fn attached_session<'a>(
        &'a self,
        channel: Uuid,
        conversation: &'a str,
    ) -> InboundCall<'a, Option<Uuid>> {
        match self.supplied() {
            Some(actions) => actions.attached_session(channel, conversation),
            None => Box::pin(async move {
                Ok(self
                    .operator
                    .attached_session(channel, conversation)
                    .await?)
            }),
        }
    }

    fn track_thread<'a>(
        &'a self,
        channel: Uuid,
        session: Uuid,
        thread: &'a str,
    ) -> InboundCall<'a, ()> {
        Box::pin(async move {
            self.threads
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .track(channel, &session.to_string(), thread);
            Ok(())
        })
    }

    fn insert<'a>(
        &'a self,
        message: &'a CommsMessage,
        attachments: &'a [StoredInboundAttachment],
    ) -> BoxFut<'a, Result<Option<CommsMessage>, StoreError>> {
        Box::pin(self.pool.transaction(None, async move |tx| {
            insert_with_attachments(tx, self.machine_id, message, attachments).await
        }))
    }

    fn settle_callback<'a>(
        &'a self,
        channel: &'a ChannelConfig,
        message: &'a mut CommsMessage,
    ) -> InboundCall<'a, bool> {
        if is_agent_menu(channel, message) {
            return Box::pin(self.operator.agent_menu(channel, message, false));
        }
        match self.supplied() {
            Some(actions) => self.telegram.settle_callback(actions, channel, message),
            None => Box::pin(async { Ok(false) }),
        }
    }

    fn accept_callback<'a>(
        &'a self,
        channel: &'a ChannelConfig,
        message: &'a mut CommsMessage,
    ) -> InboundCall<'a, Option<CommsMessage>> {
        match self.supplied() {
            Some(actions) => self.telegram.accept_callback(actions, channel, message),
            None => Box::pin(async { Ok(None) }),
        }
    }

    fn handle_session_action<'a>(
        &'a self,
        channel: &'a ChannelConfig,
        message: &'a CommsMessage,
    ) -> InboundCall<'a, bool> {
        Box::pin(async move {
            // Supplied actions answer the typed command themselves.
            if self.supplied().is_none() && is_agent_command(channel, message) {
                self.operator.agent_command(channel, message).await;
                return Ok(true);
            }
            if is_agent_menu(channel, message) {
                self.operator.agent_menu(channel, message, true).await?;
                return Ok(true);
            }
            let handled = match &self.answers {
                Answers::Supplied(actions) => {
                    actions.handle_session_action(channel, message).await?
                }
                Answers::Native { controller, .. } => {
                    controller.handle(&channel.name, message).await?
                }
            };
            if handled {
                return Ok(true);
            }
            self.telegram.dispatch_chat(channel, message).await
        })
    }

    fn release_callback(&self, id: Uuid) {
        self.operator.release_press(id);
    }

    fn emit_message_received<'a>(&'a self, message: &'a CommsMessage) -> InboundCall<'a, ()> {
        match self.supplied() {
            Some(actions) => actions.emit_message_received(message),
            None => Box::pin(async { Ok(()) }),
        }
    }

    fn operator_conversation<'a>(
        &'a self,
        channel_name: &'a str,
    ) -> BoxFut<'a, Result<Option<OperatorConversation>, StoreError>> {
        match self.supplied() {
            Some(actions) => actions.operator_conversation(channel_name),
            None => Box::pin(self.operator.operator_conversation(channel_name)),
        }
    }

    fn reconcile_operator_target<'a>(
        &'a self,
        channel: &'a ChannelConfig,
        conversation_id: &'a str,
    ) -> InboundCall<'a, OperatorTarget> {
        match self.supplied() {
            Some(actions) => actions.reconcile_operator_target(channel, conversation_id),
            None => Box::pin(async move {
                Ok(self
                    .operator
                    .reconcile_operator_target(channel, conversation_id)
                    .await?)
            }),
        }
    }

    fn claim_offline_notice<'a>(
        &'a self,
        channel_id: Uuid,
        conversation_id: &'a str,
        message_id: Uuid,
    ) -> InboundCall<'a, bool> {
        Box::pin(async move {
            Ok(
                store::claim_offline_notice(&self.pool, channel_id, conversation_id, message_id)
                    .await?,
            )
        })
    }

    fn recover_operator_messages(&self, channel_id: Uuid) -> InboundCall<'_, Vec<CommsMessage>> {
        match &self.answers {
            Answers::Supplied(_) => Box::pin(async move {
                Ok(store::recover_operator_messages(&self.pool, channel_id).await?)
            }),
            Answers::Native { actions, .. } => Box::pin(actions.recover(channel_id)),
        }
    }

    fn get_message(&self, message_id: Uuid) -> InboundCall<'_, Option<CommsMessage>> {
        Box::pin(async move { Ok(store::get_message(&self.pool, message_id).await?) })
    }

    fn handle_operator_action<'a>(
        &'a self,
        channel: &'a ChannelConfig,
        message: &'a CommsMessage,
    ) -> InboundCall<'a, bool> {
        match &self.answers {
            Answers::Supplied(actions) => actions.handle_operator_action(channel, message),
            Answers::Native { controller, .. } => {
                Box::pin(async move { Ok(controller.handle(&channel.name, message).await?) })
            }
        }
    }

    fn classify_operator_question<'a>(
        &'a self,
        channel: &'a ChannelConfig,
        message: &'a CommsMessage,
    ) -> InboundCall<'a, QuestionRoute> {
        match self.supplied() {
            Some(actions) => actions.classify_operator_question(channel, message),
            None => Box::pin(async { Ok(QuestionRoute::NoMatch) }),
        }
    }

    fn claim_operator_question<'a>(
        &'a self,
        claim: &'a OperatorQuestionClaim,
    ) -> InboundCall<'a, bool> {
        match self.supplied() {
            Some(actions) => actions.claim_operator_question(claim),
            None => Box::pin(async { Err(NO_QUESTIONS.into()) }),
        }
    }

    fn apply_operator_question<'a>(
        &'a self,
        channel: &'a ChannelConfig,
        message: &'a CommsMessage,
        claim: &'a OperatorQuestionClaim,
    ) -> InboundCall<'a, AppliedQuestion> {
        match self.supplied() {
            Some(actions) => actions.apply_operator_question(channel, message, claim),
            None => Box::pin(async { Err(NO_QUESTIONS.into()) }),
        }
    }

    fn complete_operator_message(&self, message_id: Uuid, session_id: Uuid) -> InboundCall<'_, ()> {
        Box::pin(async move {
            Ok(store::complete_operator_message(&self.pool, message_id, session_id).await?)
        })
    }

    fn operator_question_feedback<'a>(
        &'a self,
        channel: &'a ChannelConfig,
        chat_id: &'a str,
        thread_id: Option<&'a str>,
        feedback: OperatorQuestionFeedback,
    ) -> BoxFut<'a, ()> {
        match &self.answers {
            Answers::Supplied(actions) => {
                actions.operator_question_feedback(channel, chat_id, thread_id, feedback)
            }
            Answers::Native { actions, .. } => {
                Box::pin(actions.question_feedback(channel, chat_id, thread_id, feedback))
            }
        }
    }
}

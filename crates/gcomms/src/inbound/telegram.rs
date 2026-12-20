use crate::model::{ChannelConfig, CommsMessage};
use crate::polling::SinkError;
use crate::telegram_actions::TelegramActionController;
use crate::telegram_decisions::{
    DecisionContext, DecisionError, DecisionPublisher, accept_decision_callback,
    settle_decision_callback,
};
use crate::telegram_questions::TelegramQuestionController;

/// The Telegram services used by the inbound seam when the daemon wires it up.
pub struct TelegramInboundHandlers {
    pub decisions: DecisionContext,
    pub questions: TelegramQuestionController,
    pub actions: Option<TelegramActionController>,
}

impl TelegramInboundHandlers {
    pub async fn settle_callback(
        &self,
        channel: &ChannelConfig,
        publisher: Option<&dyn DecisionPublisher>,
        message: &mut CommsMessage,
    ) -> Result<bool, DecisionError> {
        settle_decision_callback(&self.decisions, channel, publisher, message).await
    }

    pub async fn accept_callback(
        &self,
        publisher: Option<&dyn DecisionPublisher>,
        message: &mut CommsMessage,
    ) -> Result<Option<CommsMessage>, DecisionError> {
        accept_decision_callback(&self.decisions, publisher, message).await
    }

    pub async fn handle_session_action(
        &self,
        channel: &ChannelConfig,
        message: &CommsMessage,
    ) -> Result<bool, SinkError> {
        if self.questions.handle(&channel.name, message).await? {
            return Ok(true);
        }
        self.handle_operator_action(channel, message).await
    }

    /// Dispatches an operator row after the drain has screened it for question replies.
    pub async fn handle_operator_action(
        &self,
        channel: &ChannelConfig,
        message: &CommsMessage,
    ) -> Result<bool, SinkError> {
        match &self.actions {
            Some(actions) => Ok(actions.handle(&channel.name, message).await?),
            None => Ok(false),
        }
    }
}

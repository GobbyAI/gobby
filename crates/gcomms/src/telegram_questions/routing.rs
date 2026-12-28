use serde_json::{Value, json};

use crate::inbound::{
    AppliedQuestion, OperatorQuestionClaim, OperatorQuestionFeedback as Feedback, QuestionRoute,
};
use crate::model::{ChannelConfig, CommsMessage};
use crate::telegram_formatting::py_strip;

use super::{
    AGENT_OFFLINE, ALREADY_RESOLVED, ANSWER_REMAINING, ANSWERED, CHOOSE_OTHER, Delivery, Prompt,
    PromptState, QuestionError, TELEGRAM, TelegramQuestionController, id_text, refresh, registry,
    same_live_channel, truthy,
};

impl TelegramQuestionController {
    /// Classifies a typed question reply without sending feedback or applying an answer.
    pub async fn classify(
        &self,
        channel: &ChannelConfig,
        message: &CommsMessage,
    ) -> Result<QuestionRoute, QuestionError> {
        let meta = &message.metadata_json;
        if message.content_type != "text"
            || channel.channel_type != TELEGRAM
            || (self.open_prompts() == 0
                && meta.get("callback_action").and_then(Value::as_str)
                    != Some(super::QUESTION_ACTION)
                && !truthy(meta.get("reply_to_message_id")))
        {
            return Ok(QuestionRoute::NoMatch);
        }
        let Some((prompt, source)) = self.typed_prompt(channel, message).await? else {
            return Ok(QuestionRoute::NoMatch);
        };
        let Some(prompt) = prompt.filter(|prompt| message.session_id == Some(prompt.session_id))
        else {
            return Ok(QuestionRoute::Terminal(Feedback::AlreadyResolved));
        };
        let state = prompt.state.lock().await;
        let Some(delivery) = bound_delivery(channel, message, &prompt, &state, source.as_ref())
            .filter(|_| !state.resolved)
        else {
            return Ok(QuestionRoute::Terminal(Feedback::AlreadyResolved));
        };
        if !self.current_binding(&prompt, delivery).await? {
            return Ok(QuestionRoute::Terminal(Feedback::AlreadyResolved));
        }
        let (question_index, question_key) = match typed_question_index(&state, &prompt.questions) {
            Ok(question) => question,
            Err(feedback) => return Ok(QuestionRoute::Terminal(feedback)),
        };
        if py_strip(&message.content).is_empty() {
            return Ok(QuestionRoute::Terminal(Feedback::None));
        }
        Ok(QuestionRoute::Answer(OperatorQuestionClaim::Answer {
            message_id: message.id,
            channel_id: channel.id,
            chat_id: delivery.chat_id.clone(),
            thread_id: delivery.thread_id.clone(),
            session_id: prompt.session_id,
            interaction_id: prompt.interaction_id,
            delivery_message_id: delivery.message_id,
            question_index,
            question_key: question_key.to_owned(),
        }))
    }

    /// Applies an answer only while its original prompt and delivery are still bound.
    pub async fn apply_claim(
        &self,
        channel: &ChannelConfig,
        message: &CommsMessage,
        claim: &OperatorQuestionClaim,
    ) -> Result<AppliedQuestion, QuestionError> {
        let OperatorQuestionClaim::Answer {
            message_id,
            channel_id,
            chat_id,
            thread_id,
            session_id,
            interaction_id,
            delivery_message_id,
            question_index,
            question_key,
        } = claim
        else {
            return Ok(AppliedQuestion::Stale);
        };
        let prompt = registry(&self.prompts).get(interaction_id).cloned();
        let Some(prompt) = prompt else {
            return Ok(AppliedQuestion::Gone);
        };
        let mut state = prompt.state.lock().await;
        if !registry(&self.prompts)
            .get(interaction_id)
            .is_some_and(|current| std::sync::Arc::ptr_eq(current, &prompt))
        {
            return Ok(AppliedQuestion::Gone);
        }
        if prompt.session_id != *session_id
            || message.id != *message_id
            || message.channel_id != *channel_id
            || channel.id != *channel_id
            || question_at(&prompt.questions, *question_index) != Some(question_key.as_str())
        {
            return Ok(AppliedQuestion::Stale);
        }
        let mut deliveries = state.deliveries.iter().filter(|delivery| {
            delivery.message_id == *delivery_message_id
                && at_destination(channel, delivery, chat_id, thread_id.as_deref())
        });
        let Some(delivery) = deliveries.next().filter(|_| deliveries.next().is_none()) else {
            return Ok(AppliedQuestion::Stale);
        };
        let active = self.comms.channel_by_name(&channel.name).await?;
        if !active
            .as_ref()
            .is_some_and(|active| same_live_channel(active, delivery))
        {
            return Ok(AppliedQuestion::Stale);
        }

        if state.answers.contains_key(question_key) {
            if state.resolved || state.answers.len() != prompt.questions.len() {
                return Ok(AppliedQuestion::AlreadyApplied);
            }
        } else {
            let answer = py_strip(&message.content);
            if state.resolved
                || state.other != Some(*question_index)
                || answer.is_empty()
                || !self.current_binding(&prompt, delivery).await?
            {
                return Ok(AppliedQuestion::Stale);
            }
            state.answers.insert(question_key.clone(), json!(answer));
            state.other = None;
        }
        let text = self.finish_answer(&prompt, &mut state).await?;
        let sent = self
            .send_feedback(
                channel,
                json!(chat_id),
                thread_id.as_ref().map(|id| json!(id)),
                text,
            )
            .await;
        if !sent {
            tracing::debug!(message_id = %message.id, "could not acknowledge a question answer");
        }
        Ok(AppliedQuestion::Applied)
    }

    pub(super) async fn handle_typed(
        &self,
        channel: &ChannelConfig,
        message: &CommsMessage,
    ) -> Result<bool, QuestionError> {
        let feedback = match self.classify(channel, message).await? {
            QuestionRoute::NoMatch => return Ok(false),
            QuestionRoute::Terminal(feedback) => feedback,
            QuestionRoute::Answer(claim) => match self.apply_claim(channel, message, &claim).await?
            {
                AppliedQuestion::Applied | AppliedQuestion::AlreadyApplied => Feedback::None,
                AppliedQuestion::Gone | AppliedQuestion::Stale => Feedback::AlreadyResolved,
            },
        };
        if let Some(text) = feedback.text() {
            self.feedback(channel, message, text).await;
        }
        Ok(true)
    }

    /// Sends the fixed acknowledgment to the destination in a completed operator claim.
    pub async fn operator_feedback(
        &self,
        channel: &ChannelConfig,
        chat_id: &str,
        thread_id: Option<&str>,
        feedback: Feedback,
    ) {
        if let Some(text) = feedback.text() {
            self.send_feedback(channel, json!(chat_id), thread_id.map(|id| json!(id)), text)
                .await;
        }
    }

    pub(super) async fn current_binding(
        &self,
        prompt: &Prompt,
        delivery: &Delivery,
    ) -> Result<bool, QuestionError> {
        let current = self
            .comms
            .attached_destination(delivery.channel_id, prompt.session_id)
            .await?;
        Ok(current.as_deref() == Some(delivery.destination.as_str()))
    }

    pub(super) async fn finish_answer(
        &self,
        prompt: &Prompt,
        state: &mut PromptState,
    ) -> Result<&'static str, QuestionError> {
        if state.answers.len() != prompt.questions.len() {
            refresh(self.comms.as_ref(), prompt, state, None).await;
            return Ok(ANSWER_REMAINING);
        }
        let response = json!({"source": TELEGRAM, "answers": state.answers});
        let accepted = prompt
            .pending
            .resolve(prompt.interaction_id, "answer", response)
            .await?;
        // A definitive resolve result seals the answers. An error leaves them available for retry.
        state.resolved = true;
        Ok(if accepted { ANSWERED } else { ALREADY_RESOLVED })
    }
}

impl Feedback {
    /// The fixed text the chat gets, if any.
    pub fn text(self) -> Option<&'static str> {
        match self {
            Self::AgentOffline => Some(AGENT_OFFLINE),
            Self::AlreadyResolved => Some(ALREADY_RESOLVED),
            Self::ChooseOther => Some(CHOOSE_OTHER),
            Self::None => None,
        }
    }
}

pub(super) fn bound_delivery<'a>(
    channel: &ChannelConfig,
    message: &CommsMessage,
    prompt: &Prompt,
    state: &'a PromptState,
    source: Option<&CommsMessage>,
) -> Option<&'a Delivery> {
    if message.channel_id != channel.id {
        return None;
    }
    let meta = &message.metadata_json;
    let chat = meta.get("chat_id").and_then(id_text)?;
    let thread = meta.get("message_thread_id").and_then(id_text);
    let source_id = meta.get("callback_source_id").and_then(Value::as_str);
    if let Some(session) = meta.get("callback_session_id").and_then(Value::as_str)
        && session != prompt.session_id.to_string()
    {
        return None;
    }
    state.deliveries.iter().find(|delivery| {
        at_destination(channel, delivery, &chat, thread.as_deref())
            && source_id.is_none_or(|id| id == delivery.message_id.to_string())
            && source.is_none_or(|source| source.id == delivery.message_id)
    })
}

fn at_destination(
    channel: &ChannelConfig,
    delivery: &Delivery,
    chat: &str,
    thread: Option<&str>,
) -> bool {
    same_live_channel(channel, delivery)
        && delivery.chat_id == chat
        && delivery.thread_id.as_deref() == thread
}

fn question_at(questions: &[Value], index: usize) -> Option<&str> {
    questions.get(index)?.get("question")?.as_str()
}

fn typed_question_index<'a>(
    state: &PromptState,
    questions: &'a [Value],
) -> Result<(usize, &'a str), Feedback> {
    let index = state.other.ok_or(Feedback::ChooseOther)?;
    let key = question_at(questions, index).ok_or(Feedback::ChooseOther)?;
    if state.answers.contains_key(key) {
        return Err(Feedback::AlreadyResolved);
    }
    Ok((index, key))
}

#[cfg(test)]
mod tests {
    use serde_json::{Map, json};

    use crate::inbound::OperatorQuestionFeedback;

    use super::{super::PromptState, typed_question_index};

    #[test]
    fn typed_question_with_answered_other_key_is_terminal() {
        let state = PromptState {
            other: Some(0),
            answers: Map::from_iter([("subject".into(), json!("prior answer"))]),
            ..PromptState::default()
        };
        let questions = [json!({"question": "subject"})];

        assert_eq!(
            typed_question_index(&state, &questions),
            Err(OperatorQuestionFeedback::AlreadyResolved)
        );
    }
}

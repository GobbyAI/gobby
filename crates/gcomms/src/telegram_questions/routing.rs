use crate::inbound::{AppliedQuestion, OperatorQuestionClaim, QuestionRoute};
use crate::model::{ChannelConfig, CommsMessage};

use super::{QuestionError, TelegramQuestionController};

impl TelegramQuestionController {
    /// Classifies a typed question reply without sending feedback or applying an answer.
    pub async fn classify(
        &self,
        _channel: &ChannelConfig,
        _message: &CommsMessage,
    ) -> Result<QuestionRoute, QuestionError> {
        Ok(QuestionRoute::NoMatch)
    }

    /// Applies an answer only while its original prompt and delivery are still bound.
    pub async fn apply_claim(
        &self,
        _channel: &ChannelConfig,
        _message: &CommsMessage,
        _claim: &OperatorQuestionClaim,
    ) -> Result<AppliedQuestion, QuestionError> {
        Ok(AppliedQuestion::Gone)
    }
}

#[cfg(test)]
fn typed_question_index(
    _state: &super::PromptState,
    _questions: &[serde_json::Value],
) -> Result<usize, crate::inbound::OperatorQuestionFeedback> {
    Err(crate::inbound::OperatorQuestionFeedback::ChooseOther)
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

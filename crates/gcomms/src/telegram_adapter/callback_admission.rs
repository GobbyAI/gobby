//! Policy boundary for an inspected native Telegram callback scope.

use std::sync::Arc;

use gobby_core::route_family::BoxFut;
use serde_json::Value;
use uuid::Uuid;

use super::{CallbackMode, TelegramAdapter, TelegramBot, TelegramHttp, parse_telegram_update};
use crate::adapter::{AdapterError, InboundMessage};
use crate::store::StoreError;
use crate::telegram_callbacks::{CallbackResolution, callback_message, platform_identifier};
use crate::telegram_inbound::valid_update_ids;

// A fixed text: the cause can name a relation or the hub's address.
const UNCHECKED: &str = "a Telegram button press could not be checked";

/// The verified source and registered scope, without a token or selected value.
pub struct CallbackCandidate {
    pub channel_id: Uuid,
    pub sender_id: String,
    pub chat_id: String,
    pub message_id: String,
    pub topic_id: Option<u64>,
    pub session_id: Option<Uuid>,
    pub action: Option<String>,
    pub source_id: Option<Uuid>,
    pub keyboard_generation: u64,
}

/// Marks the policy generation that admitted an inspected scope.
pub struct CallbackGrant(pub u64);

/// Authorizes a registered scope before the adapter can consume its callback.
pub trait CallbackAdmission: Send + Sync {
    /// `None` refuses the press for good. An error decides nothing: Telegram delivers it again.
    fn admit<'a>(
        &'a self,
        candidate: &'a CallbackCandidate,
    ) -> BoxFut<'a, Result<Option<CallbackGrant>, StoreError>>;

    fn is_current(&self, grant: &CallbackGrant) -> bool;
}

pub(crate) struct CallbackOrigin<'a> {
    pub(crate) callback_id: &'a str,
    pub(crate) from_user: &'a Value,
    pub(crate) chat: &'a Value,
    pub(crate) chat_id: String,
    pub(crate) user_id: String,
    pub(crate) thread_id: Option<String>,
    pub(crate) message_id: Option<String>,
    pub(crate) data: &'a str,
    topic: Option<&'a Value>,
}

impl<'a> CallbackOrigin<'a> {
    pub(crate) fn parse(update: &'a Value) -> Option<Self> {
        let query = update.get("callback_query")?;
        let callback_id = query.get("id")?.as_str().filter(|id| !id.is_empty())?;
        let from_user = query.get("from")?;
        let message = query.get("message")?;
        let chat = message.get("chat")?;
        let topic = message.get("message_thread_id");
        Some(Self {
            callback_id,
            from_user,
            chat,
            chat_id: platform_identifier(chat.get("id"))?,
            user_id: platform_identifier(from_user.get("id"))?,
            thread_id: topic
                .and_then(Value::as_u64)
                .filter(|&id| id > 0)
                .map(|id| id.to_string()),
            message_id: platform_identifier(message.get("message_id")),
            data: query.get("data").and_then(Value::as_str).unwrap_or(""),
            topic,
        })
    }

    pub(crate) fn native_topic(&self) -> Option<Option<u64>> {
        match self.topic {
            None => Some(None),
            Some(topic) => topic
                .as_i64()
                .filter(|&id| id > 0)
                .map(|id| Some(id as u64)),
        }
    }
}

impl TelegramAdapter {
    pub(super) async fn decode_update(
        &self,
        update: &Value,
        connection: &Arc<TelegramHttp>,
    ) -> Option<Result<InboundMessage, AdapterError>> {
        let (policy, origin, candidate, binding) = {
            let mut state = self.state();
            let state = &mut *state;
            let selected = state
                .session
                .as_ref()
                .filter(|session| Arc::ptr_eq(&session.http, connection))?;
            if selected.callback_mode == CallbackMode::Legacy
                || update.get("callback_query").is_none()
            {
                let bot = TelegramBot {
                    username: selected.bot_username.as_deref(),
                    user_id: selected.bot_user_id.as_deref(),
                };
                return parse_telegram_update(update, bot, &mut state.callbacks).map(Ok);
            }
            let policy = self.callback_admission.as_ref()?;
            if !valid_update_ids(update) {
                return None;
            }
            let origin = CallbackOrigin::parse(update)?;
            let (candidate, binding) = state
                .callbacks
                .inspect_native(&origin, selected.channel_id)?;
            (policy, origin, candidate, binding)
        };
        let grant = match policy.admit(&candidate).await {
            Ok(grant) => grant?,
            Err(_) => return Some(Err(AdapterError::Platform(UNCHECKED.to_owned()))),
        };
        let selection = {
            let mut state = self.state();
            let selected = state.session.as_ref()?;
            if !Arc::ptr_eq(&selected.http, connection)
                || selected.channel_id != candidate.channel_id
                || !policy.is_current(&grant)
            {
                return None;
            }
            state.callbacks.select_native(&binding)?
        };
        Some(Ok(callback_message(
            update,
            origin,
            CallbackResolution::Selected(selection),
        )))
    }
}

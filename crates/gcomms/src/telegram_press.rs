//! Who may press the button of an agent's decision in Telegram.
//!
//! Stricter than Python, which checks the chat, the message and the button but never the
//! presser. A sender the channel admits may answer a decision only when:
//!
//! - they are the channel's operator: the one entry of `allow_from`, matched by the sender id
//!   Telegram delivers and never by a name, on a channel with an operator project; or
//! - the decision was asked by their own comms session, in their private chat.
//!
//! A decision whose asking session is gone is answered by nobody, because its answer would
//! reach no one.

use gobby_core::postgres_pool::{Pool, Transaction};
use serde_json::{Map, json};
use uuid::Uuid;

use crate::adapter::InboundMessage;
use crate::inbound_access::{allowed_senders, evaluate_group_message, operator_sender};
use crate::model::ChannelConfig;
use crate::store::{self, StoreError};

/// The decision's asking session, if it still exists.
const ASKER: &str = "\
SELECT s.id, s.source FROM comms_messages AS m \
JOIN sessions AS s ON s.id = m.session_id \
WHERE m.id = $1 AND m.channel_id = $2";

/// Whether the presser's own session is the asker.
const OWN_SESSION: &str = "\
SELECT 1 FROM comms_identities \
WHERE channel_id = $1 AND external_user_id = $2 AND session_id = $3";

/// One sender's press of one stored decision's button.
#[derive(Clone)]
pub struct Press {
    pub channel_id: Uuid,
    pub decision_id: Uuid,
    /// The sender id Telegram delivered with the press.
    pub sender_id: String,
    pub chat_id: String,
    pub in_topic: bool,
}

impl Press {
    /// Whether the press counts now. A failed read is an error, neither an approval nor a
    /// refusal. Whoever writes checks again with [`permitted`].
    pub async fn allowed(&self, pool: &Pool) -> Result<bool, StoreError> {
        pool.transaction(None, async |tx| self.check(tx, false).await)
            .await
    }

    /// With `hold`, the channel's settings and the asker stay as read until `tx` ends.
    async fn check(&self, tx: &Transaction<'_>, hold: bool) -> Result<bool, StoreError> {
        let Some(channel) = store::channel_in(tx, self.channel_id, hold).await? else {
            return Ok(false);
        };
        if !channel.enabled
            || channel.channel_type != "telegram"
            || !sender_admitted(&channel, &self.sender_id, &self.chat_id, self.in_topic)
        {
            return Ok(false);
        }
        let lock = if hold { " FOR KEY SHARE OF s" } else { "" };
        let asker = tx
            .query_opt(
                &format!("{ASKER}{lock}"),
                &[&self.decision_id, &self.channel_id],
            )
            .await?;
        let Some(asker) = asker else {
            return Ok(false);
        };
        if operator_sender(&channel).as_ref() == Some(&self.sender_id) {
            return Ok(true);
        }
        if !is_private(&self.sender_id, &self.chat_id, self.in_topic)
            || asker.try_get::<_, Option<&str>>("source")? != Some("comms")
        {
            return Ok(false);
        }
        let asker: Uuid = asker.try_get("id")?;
        let own = tx
            .query_opt(OWN_SESSION, &[&self.channel_id, &self.sender_id, &asker])
            .await?;
        Ok(own.is_some())
    }
}

/// Whether the write `tx` is about to make is allowed: always without a press, and otherwise
/// only while the press still counts. The channel and the asking session stay locked until `tx`
/// ends; the presser's identity is read without a lock.
pub(crate) async fn permitted(
    press: Option<&Press>,
    tx: &Transaction<'_>,
) -> Result<bool, StoreError> {
    match press {
        Some(press) => press.check(tx, true).await,
        None => Ok(true),
    }
}

/// Whether the channel admits a button press by this sender in this chat at all.
pub fn sender_admitted(
    channel: &ChannelConfig,
    sender_id: &str,
    chat_id: &str,
    in_topic: bool,
) -> bool {
    if is_private(sender_id, chat_id, in_topic) {
        let allowed = allowed_senders(&channel.config_json);
        return allowed.contains(sender_id) || allowed.contains("*");
    }
    if !chat_id.parse::<i64>().is_ok_and(|id| id < 0) {
        return false;
    }
    let message = InboundMessage {
        content: String::new(),
        content_type: "callback".into(),
        platform_message_id: None,
        platform_thread_id: None,
        platform_destination: chat_id.to_owned(),
        sender: None,
        attachments: Vec::new(),
        metadata: Map::from_iter([
            ("is_group".into(), json!(true)),
            ("chat_id".into(), json!(chat_id)),
            ("external_user_id".into(), json!(sender_id)),
        ]),
    };
    evaluate_group_message(&channel.config_json, &message).authorized
}

fn is_private(sender_id: &str, chat_id: &str, in_topic: bool) -> bool {
    chat_id == sender_id && !in_topic
}

//! Turns the frames of one chat turn into one reply in the message's conversation
//! (`src/gobby/communications/chat_transport.py`).

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use gobby_comms::responder::ResponderContext;
use gobby_core::admission::py_strip;
use gobby_core::family::websocket::{WsFrame, WsSendRefused, WsSender};
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::chat_backend::{ChatComms, is_private};

/// What a group or topic gets in place of an error's own text.
pub const GROUP_ERROR: &str = "The agent could not answer this message.";

/// The frame sink of one turn.
pub struct ChatReplyTransport {
    comms: Arc<dyn ChatComms>,
    context: ResponderContext,
    turn: Mutex<Turn>,
}

struct Turn {
    /// The session that answers, which can differ from the message's.
    session_id: Option<Uuid>,
    text: String,
    /// Whether the agent waited for an approval, which the conversation is not shown.
    waited: bool,
    ended: bool,
    stopped: bool,
    answered: bool,
}

/// How a turn ended, with the text it leaves to send.
enum End {
    Reply(String),
    Error(String),
}

impl Turn {
    /// Takes one frame in. A turn ends once, before anything is sent for it.
    fn take(&mut self, frame: &Value) -> Option<End> {
        if self.ended {
            return None;
        }
        match frame["type"].as_str()? {
            "session_info" => {
                let named = frame["db_session_id"].as_str();
                if let Some(id) = named.and_then(|id| Uuid::parse_str(id).ok()) {
                    self.session_id = Some(id);
                }
                None
            }
            // What the agent says before a tool call is not its answer.
            "tool_status" => {
                self.text.clear();
                self.waited |= frame["status"] == "pending_approval";
                None
            }
            "plan_pending_approval" => {
                self.waited = true;
                None
            }
            "chat_stream" => {
                let interrupted = frame["interrupted"] == true;
                self.text
                    .push_str(frame["content"].as_str().unwrap_or_default());
                self.ended = interrupted || frame["done"] == true;
                let text = self.ended.then(|| std::mem::take(&mut self.text))?;
                if !interrupted && !py_strip(&text).is_empty() {
                    return Some(End::Reply(text));
                }
                // Nobody here saw the wait, so its end is told.
                self.waited.then(|| End::Error(String::new()))
            }
            "error" => {
                self.ended = true;
                let text = frame["message"].as_str().unwrap_or_default();
                Some(End::Error(text.to_owned()))
            }
            _ => None,
        }
    }
}

impl ChatReplyTransport {
    pub fn new(comms: Arc<dyn ChatComms>, context: ResponderContext) -> Self {
        let turn = Mutex::new(Turn {
            session_id: context.message.session_id,
            text: String::new(),
            waited: false,
            ended: false,
            stopped: false,
            answered: false,
        });
        Self {
            comms,
            context,
            turn,
        }
    }

    /// Ends the turn from this side: nothing more is sent for it.
    pub(super) fn stop(&self) {
        let mut turn = self.turn();
        turn.ended = true;
        turn.stopped = true;
    }

    pub(super) fn is_stopped(&self) -> bool {
        self.turn().stopped
    }

    pub(super) fn answered(&self) -> bool {
        self.turn().answered
    }

    fn turn(&self) -> MutexGuard<'_, Turn> {
        self.turn.lock().unwrap_or_else(PoisonError::into_inner)
    }

    async fn finish(&self, end: End, session_id: Option<Uuid>) -> Result<(), WsSendRefused> {
        let text = match end {
            End::Reply(_) if self.mirrored(session_id).await? => return Ok(()),
            End::Reply(text) => text,
            // The text can quote a private rule. No mirror carries an error.
            End::Error(text) if is_private(&self.context) && !py_strip(&text).is_empty() => text,
            End::Error(_) => GROUP_ERROR.to_owned(),
        };
        let mut metadata = Map::new();
        metadata.insert(
            "platform_destination".into(),
            json!(self.context.conversation_id),
        );
        if let Some(thread) = &self.context.message.platform_thread_id {
            metadata.insert("thread_id".into(), json!(thread));
        }
        self.comms
            .send_reply(&self.context.channel, &text, session_id, metadata)
            .await
            .map_err(|_| WsSendRefused)
    }

    /// Whether the session is attached to this conversation, where its replies are mirrored.
    async fn mirrored(&self, session_id: Option<Uuid>) -> Result<bool, WsSendRefused> {
        let Some(session_id) = session_id else {
            return Ok(false);
        };
        let context = &self.context;
        let attached = self
            .comms
            .attached_destination(context.channel.id, session_id)
            .await
            .map_err(|error| {
                tracing::warn!(%error, %session_id, "a chat turn's attachment could not be read");
                WsSendRefused
            })?;
        let chat = &context.conversation_id;
        let here = match &context.message.platform_thread_id {
            Some(thread) => format!("topic:{chat}:{thread}"),
            None if context.is_group => format!("group:{chat}"),
            None => format!("dm:{chat}"),
        };
        Ok(attached.is_some_and(|attached| attached == here))
    }
}

impl WsSender for ChatReplyTransport {
    /// The returned future sends the reply, so a turn dropped before it ends sends nothing.
    fn send(&self, frame: WsFrame) -> BoxFut<'_, Result<(), WsSendRefused>> {
        let WsFrame::Text(frame) = frame else {
            return Box::pin(async { Ok(()) });
        };
        let frame = serde_json::from_str(&frame).unwrap_or(Value::Null);
        let (end, session_id) = {
            let mut turn = self.turn();
            (turn.take(&frame), turn.session_id)
        };
        Box::pin(async move {
            match end {
                Some(end) => {
                    let answered = matches!(end, End::Reply(_));
                    self.finish(end, session_id).await?;
                    if answered {
                        self.turn().answered = true;
                    }
                    Ok(())
                }
                None => Ok(()),
            }
        })
    }

    fn close(&self, _: u16, _: String) -> BoxFut<'_, Result<(), WsSendRefused>> {
        Box::pin(async { Ok(()) })
    }
}

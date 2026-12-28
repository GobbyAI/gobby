use std::time::Duration;

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::{TelegramAdapter, http_error, outbound_thread_id, platform_error, py_str, truthy};
use crate::adapter::{
    AdapterError, OutboundMessage, TranscriptPart, TranscriptRender, TranscriptSendError,
};
use crate::telegram_formatting::{TELEGRAM_MAX_MESSAGE_LENGTH, labeled_chunks};
use crate::telegram_http::{TelegramHttp, TelegramHttpError};
use crate::telegram_link_previews::normalize_link_preview_options;

fn send_payload(
    destination: &str,
    text: &str,
    previews: Option<&Map<String, Value>>,
    markup: Option<&Value>,
    thread: Option<i64>,
) -> Value {
    let mut payload = json!({"chat_id": destination, "text": text, "parse_mode": "HTML"});
    if let Some(options) = previews {
        payload["link_preview_options"] = Value::Object(options.clone());
    }
    if let Some(markup) = markup {
        payload["reply_markup"] = markup.clone();
    }
    if let Some(thread) = thread {
        payload["message_thread_id"] = json!(thread);
    }
    payload
}

fn response_id(answer: &Map<String, Value>) -> Option<&Value> {
    answer
        .get("result")?
        .get("message_id")
        .filter(|id| !id.is_null())
}

impl TelegramAdapter {
    pub(super) async fn send_chunks(
        &self,
        http: &TelegramHttp,
        message: &OutboundMessage,
        chunks: &[String],
        link_preview_options: Option<&Map<String, Value>>,
        reply_markup: Option<&Value>,
        thread_id: Option<i64>,
    ) -> Result<Vec<String>, AdapterError> {
        let mut message_ids = Vec::with_capacity(chunks.len());
        for (index, chunk) in chunks.iter().enumerate() {
            let payload = send_payload(
                &message.platform_destination,
                chunk,
                link_preview_options,
                reply_markup.filter(|_| index + 1 == chunks.len()),
                thread_id,
            );
            let answer = http
                .post_json("sendMessage", &payload, message.id.as_deref(), &|wait| {
                    self.rate_limited(wait)
                })
                .await
                .map_err(http_error)?;
            if !answer.get("ok").is_some_and(truthy) {
                let description = answer
                    .get("description")
                    .map_or_else(|| "unknown Telegram API error".to_owned(), py_str);
                return Err(AdapterError::Platform(format!(
                    "Telegram sendMessage failed: {}",
                    http.clean_description(&description)
                )));
            }
            let message_id = response_id(&answer)
                .ok_or_else(|| platform_error("Telegram sendMessage returned no message_id"))?;
            message_ids.push(py_str(message_id));
        }
        Ok(message_ids)
    }

    pub(super) fn render_transcript_parts(
        &self,
        message: &OutboundMessage,
        saved_previews: Option<&Value>,
    ) -> Result<TranscriptRender, TranscriptSendError> {
        let previews = {
            let state = self.state();
            let session = state
                .session
                .as_ref()
                .ok_or(TranscriptSendError::Unavailable)?;
            match saved_previews {
                Some(value) => normalize_link_preview_options(value, "stored link_preview_options")
                    .map_err(|_| TranscriptSendError::Failed)?,
                None => session.link_preview_options.clone(),
            }
        };
        if message.platform_destination.is_empty() {
            return Err(TranscriptSendError::Failed);
        }
        let thread = message
            .platform_thread_id
            .as_deref()
            .filter(|thread| !thread.is_empty())
            .map(outbound_thread_id)
            .transpose()
            .map_err(|_| TranscriptSendError::Failed)?;
        let chunks = labeled_chunks(
            &message.content,
            TELEGRAM_MAX_MESSAGE_LENGTH,
            message
                .metadata
                .get("telegram_sender_label")
                .and_then(Value::as_str),
        )
        .map_err(|_| TranscriptSendError::Failed)?;
        let payloads: Vec<_> = chunks
            .iter()
            .map(|chunk| {
                send_payload(
                    &message.platform_destination,
                    chunk,
                    previews.as_ref(),
                    None,
                    thread,
                )
            })
            .collect();
        let encoded = serde_json::to_vec(&json!({"version": 1, "parts": &payloads}))
            .map_err(|_| TranscriptSendError::Failed)?;
        Ok(TranscriptRender {
            digest: Sha256::digest(encoded).into(),
            parts: payloads.into_iter().map(TranscriptPart).collect(),
            link_preview_options: previews.map_or(Value::Null, Value::Object),
        })
    }

    pub(super) async fn send_transcript_once(
        &self,
        part: &TranscriptPart,
    ) -> Result<String, TranscriptSendError> {
        let http = self.http().map_err(|_| TranscriptSendError::Unavailable)?;
        let answer = match http.call_once("sendMessage", Some(&part.0)).await {
            Ok(answer) => answer,
            Err(TelegramHttpError::Status {
                status: 429,
                retry_after,
                ..
            }) => {
                let wait = retry_after.unwrap_or(Duration::ZERO);
                self.rate_limited(wait);
                return Err(TranscriptSendError::RateLimited(wait));
            }
            Err(_) => return Err(TranscriptSendError::Failed),
        };
        if answer.get("ok").and_then(Value::as_bool) != Some(true) {
            return Err(TranscriptSendError::Failed);
        }
        response_id(&answer)
            .and_then(Value::as_i64)
            .filter(|id| *id > 0)
            .map(|id| id.to_string())
            .ok_or(TranscriptSendError::Failed)
    }
}

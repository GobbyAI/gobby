use std::time::Duration;

use gobby_core::config::exact_key_default;
use gobby_core::family::ConfigEpoch;
use gobby_core::route_family::BoxFut;
use serde_json::{Value, json};
use tokio::time::{Instant, timeout_at};

use super::HubInboundSink;
use crate::model::CommsMessage;
use crate::telegram_formatting::py_strip;

pub(super) struct VoiceSnapshot {
    pub bytes: Vec<u8>,
    pub mime: String,
}

pub(super) fn transcription_timeout(config: &ConfigEpoch) -> Option<Duration> {
    const TIMEOUT_KEY: &str = "voice.transcription_timeout_seconds";
    let valid_duration = |value: &Value| {
        value
            .as_f64()
            .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
            .filter(|duration| !duration.is_zero())
    };
    config
        .active_values
        .get(TIMEOUT_KEY)
        .and_then(valid_duration)
        .or_else(|| exact_key_default(TIMEOUT_KEY).and_then(valid_duration))
}

#[derive(Debug, thiserror::Error)]
#[error("voice transcription failed")]
pub struct TranscribeError;

/// Transcribes an admitted voice snapshot within the supplied deadline.
pub trait Transcriber: Send + Sync {
    fn available(&self) -> bool;

    fn transcribe<'a>(
        &'a self,
        bytes: &'a [u8],
        mime: &'a str,
        deadline: Instant,
    ) -> BoxFut<'a, Result<String, TranscribeError>>;
}

impl HubInboundSink {
    pub(super) async fn transcribe_voice(
        &self,
        row: &mut CommsMessage,
        snapshot: Option<VoiceSnapshot>,
    ) {
        if row.metadata_json.get("voice_note").and_then(Value::as_bool) != Some(true) {
            return;
        }
        let status = match self
            .transcriber
            .as_deref()
            .filter(|engine| engine.available())
        {
            None => "unavailable",
            Some(engine) => match (
                snapshot,
                Instant::now().checked_add(self.transcription_timeout),
            ) {
                (Some(snapshot), Some(deadline)) => match timeout_at(
                    deadline,
                    engine.transcribe(&snapshot.bytes, &snapshot.mime, deadline),
                )
                .await
                {
                    Ok(Ok(transcript)) if py_strip(&transcript).is_empty() => "empty",
                    Ok(Ok(transcript)) => {
                        let caption = py_strip(&row.content);
                        if !caption.is_empty() {
                            row.metadata_json["voice_note_caption"] = json!(caption);
                        }
                        row.content = py_strip(&transcript).to_owned();
                        "completed"
                    }
                    Ok(Err(_)) => voice_failed(row, "transcription"),
                    Err(_) => voice_failed(row, "timeout"),
                },
                (None, _) => voice_failed(row, "missing_audio"),
                (_, None) => voice_failed(row, "invalid_deadline"),
            },
        };
        row.metadata_json["voice_transcription_status"] = json!(status);
    }
}

fn voice_failed(row: &CommsMessage, error_kind: &str) -> &'static str {
    tracing::warn!(message_id = %row.id, error_kind, "communications voice transcription failed");
    "failed"
}

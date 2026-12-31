//! Native Voice HTTP response envelopes.

use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::http::header::{CONTENT_TYPE, HeaderValue};
use axum::response::Response;
use gobby_core::admission::{Admission, Caller, Refusal};
use gobby_core::family::FamilyContext;
use reqwest::Url;
use serde_json::{Map, Value, json};

use crate::VoiceStatusSnapshot;
use crate::engine::{SpeechRuntime, SpeechSettings, SpeechStatus};

mod audio;
mod openai;
mod upload;

#[cfg(test)]
mod tests;

const DEFAULT_AUDIO_BYTES: usize = 100_000_000;
const MAX_AUDIO_BYTES: u64 = 500_000_000;

pub(crate) async fn transcribe(
    State(context): State<Arc<FamilyContext>>,
    request: Request,
) -> Response {
    if !matches!(
        request.extensions().get::<Admission>(),
        Some(Admission::Admitted(Caller::RuntimeGrant(_)))
    ) {
        return Refusal::new(StatusCode::FORBIDDEN, Some("runtime_grant_required")).into_response();
    }

    let epoch = context.config_epoch();
    let values = &epoch.active_values;
    if !values.contains_key("voice.enabled") {
        let (status, body) = audio::AudioError::Unavailable.reply();
        return json_reply(status, body);
    }
    let limit = values
        .get("chat.attachment_max_file_bytes")
        .and_then(Value::as_u64)
        .filter(|size| (1..=MAX_AUDIO_BYTES).contains(size))
        .and_then(|size| usize::try_from(size).ok())
        .unwrap_or(DEFAULT_AUDIO_BYTES);
    let (parts, body) = request.into_parts();
    let mut form = match upload::read(&parts.headers, body, limit).await {
        Ok(form) => form,
        Err(error) => return upload_error(error),
    };
    let Some(file) = form.file.take() else {
        return json_reply(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"detail": [{
                "type": "missing", "loc": ["body", "file"], "msg": "Field required", "input": null,
            }]}),
        );
    };

    let (status, body) = match audio::execute(context, epoch, form, file).await {
        Ok(body) => (StatusCode::OK, body),
        Err(error) => error.reply(),
    };
    json_reply(status, body)
}

fn upload_error(error: upload::UploadError) -> Response {
    use upload::UploadError;

    let (status, detail) = match error {
        UploadError::Invalid(reason) => (StatusCode::BAD_REQUEST, json!(reason)),
        UploadError::TooLarge(limit) => (
            StatusCode::PAYLOAD_TOO_LARGE,
            json!(format!("Audio exceeds {limit} byte limit")),
        ),
        UploadError::RequestTooLarge(limit) => (
            StatusCode::PAYLOAD_TOO_LARGE,
            json!(format!("Multipart request exceeds {limit} byte limit")),
        ),
        UploadError::TextInsteadOfFile(input) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            json!([{
                "type": "value_error", "loc": ["body", "file"],
                "msg": "Value error, Expected UploadFile, received: <class 'str'>",
                "input": input, "ctx": {"error": {}},
            }]),
        ),
        UploadError::FileInsteadOfField(field) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            json!([{
                "type": "string_type", "loc": ["body", field], "msg": "Input should be a valid string",
            }]),
        ),
    };
    json_reply(status, json!({"detail": detail}))
}

pub(crate) async fn status(
    State(context): State<Arc<FamilyContext>>,
    request: Request,
) -> Response {
    if let Some(detail) = request.uri().query().and_then(invalid_status_query) {
        return json_reply(StatusCode::UNPROCESSABLE_ENTITY, json!({"detail": detail}));
    }
    let epoch = context.config_epoch();
    let values = &epoch.active_values;
    let snapshot = context.extension::<VoiceStatusSnapshot>();
    let body = if values.contains_key("voice.enabled") {
        let mut body = configured_status(snapshot.as_deref(), values);
        if let Some(speech) = context.extension::<SpeechRuntime>() {
            let settings = SpeechSettings::read(
                values,
                body["enabled"].as_bool().unwrap_or(false),
                body["tts_enabled"].as_bool().unwrap_or(true),
            );
            if let Some(status) = speech.status(&settings) {
                match status {
                    SpeechStatus::Ready | SpeechStatus::Downloadable => {
                        body["tts_available"] = json!(true);
                        body["tts_reason"] = json!("");
                        if settings.provider == "local" {
                            body["tts_capabilities"] = speech_capabilities(true);
                        }
                        body["tts_warmup_status"] =
                            json!(if matches!(status, SpeechStatus::Ready) {
                                "ready"
                            } else {
                                "idle"
                            });
                        let stt_ready =
                            body["stt_enabled"] == false || body["stt_warmup_status"] == "ready";
                        body["voice_ready"] = json!(stt_ready);
                    }
                    SpeechStatus::Warming => {
                        body["tts_reason"] = json!("TTS is warming up");
                        body["tts_warmup_status"] = json!("loading");
                        body["voice_loading"] = json!(true);
                    }
                    SpeechStatus::Refused(reason) => body["tts_reason"] = json!(reason),
                    SpeechStatus::Failed(reason) => {
                        body["tts_warmup_status"] = json!("error");
                        body["tts_warmup_error"] = json!(reason);
                        body["tts_reason"] = json!(reason);
                    }
                }
            }
        }
        body
    } else if let Some(snapshot) = snapshot {
        json!({
            "enabled": snapshot.enabled,
            "stt_enabled": snapshot.stt_enabled,
            "tts_enabled": snapshot.tts_enabled,
        })
    } else {
        return Refusal::new(
            StatusCode::SERVICE_UNAVAILABLE,
            Some("voice_status_unavailable"),
        )
        .into_response();
    };
    let mut body = body;
    if crate::stt::WhisperSettings::enabled(values)
        && let Some(engine) = context.extension::<Arc<dyn crate::stt::SttEngine>>()
        && let Ok(Some(reason)) =
            tokio::task::spawn_blocking(move || engine.cache_permissions_reason()).await
    {
        body["stt_reason"] = json!(reason);
    }
    json_reply(StatusCode::OK, body)
}

fn invalid_status_query(query: &str) -> Option<Vec<Value>> {
    let mut url = Url::parse("http://localhost/").expect("constant URL");
    url.set_query(Some(query));
    let mut values = [None, None];
    for (key, value) in url.query_pairs() {
        match key.as_ref() {
            "want_stt" => values[0] = Some(value),
            "want_tts" => values[1] = Some(value),
            _ => {}
        }
    }
    let detail: Vec<_> = ["want_stt", "want_tts"]
        .into_iter()
        .zip(values)
        .filter_map(|(key, value)| {
            let value = value?;
            (!matches!(
                value.to_ascii_lowercase().as_str(),
                "0" | "1" | "f" | "false" | "n" | "no" | "off" | "on" | "t" | "true" | "y" | "yes"
            ))
            .then(|| {
                json!({
                    "type": "bool_parsing",
                    "loc": ["query", key],
                    "msg": "Input should be a valid boolean, unable to interpret input",
                    "input": value,
                })
            })
        })
        .collect();
    (!detail.is_empty()).then_some(detail)
}

pub(crate) fn configured_status(
    snapshot: Option<&VoiceStatusSnapshot>,
    values: &Map<String, Value>,
) -> Value {
    let switch = |key, fallback| values.get(key).and_then(Value::as_bool).unwrap_or(fallback);
    let label = |key, fallback| values.get(key).and_then(Value::as_str).unwrap_or(fallback);
    let enabled = switch("voice.enabled", snapshot.is_some_and(|s| s.enabled));
    let stt_enabled = switch("voice.stt_enabled", snapshot.is_none_or(|s| s.stt_enabled));
    let tts_enabled = switch("voice.tts_enabled", snapshot.is_none_or(|s| s.tts_enabled));
    let stt_reason = engine_reason(enabled, stt_enabled, "STT");
    let speech = SpeechSettings::read(values, enabled, tts_enabled);
    let tts_reason = speech
        .refusal(None)
        .unwrap_or_else(|| "TTS runtime unavailable".into());
    let crane = enabled && tts_enabled && speech.provider == "crane";
    json!({
        "enabled": enabled,
        "stt_enabled": stt_enabled,
        "stt_available": false,
        "stt_reason": stt_reason,
        "whisper_model": label("voice.whisper_model_size", "base"),
        "stt_warmup_status": "idle",
        "stt_warmup_error": "",
        "tts_enabled": tts_enabled,
        "tts_warmup_status": "idle",
        "tts_warmup_error": "",
        "voice_ready": false,
        "voice_loading": false,
        "tts_provider": speech.provider,
        "tts_available": false,
        "tts_reason": tts_reason,
        "tts_backend_kind": if crane { "external" } else { "embedded" },
        "tts_capabilities": speech_capabilities(crane),
        "transcription_enabled": audio::remote_available(values, audio::Task::Transcribe),
        "translation_enabled": audio::remote_available(values, audio::Task::Translate),
    })
}

pub(crate) fn speech_capabilities(available: bool) -> Value {
    json!({
        "supports_reference_audio": available,
        "supports_reference_text": available,
        "supports_streaming": available,
        "supports_voice_cloning": available,
    })
}

fn engine_reason(voice_enabled: bool, enabled: bool, engine: &str) -> String {
    if !voice_enabled {
        "Voice not enabled in config".into()
    } else if !enabled {
        format!("{engine} disabled in config")
    } else {
        format!("{engine} runtime unavailable")
    }
}

fn json_reply(status: StatusCode, body: Value) -> Response {
    let mut response = Response::new(Body::from(body.to_string()));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
        .headers_mut()
        .insert("x-gobby-served-by", HeaderValue::from_static("gdaemon"));
    response
}

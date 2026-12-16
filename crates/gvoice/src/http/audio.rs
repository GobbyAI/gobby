//! Active configuration, provider selection, and audio responses.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use gobby_core::family::FamilyContext;
use gobby_runtime::secrets::SecretStore;
use serde_json::{Map, Value, json};

use crate::stt::{SttEngine, SttError, TranscribeRequest, TranscriptionTask};

use super::openai::{self, AudioOutput, AudioRequest};
use super::upload::{AudioFile, AudioForm};

const BINDINGS: &str = "voice.openai_compatible_audio";

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Task {
    Transcribe,
    Translate,
}

impl Task {
    fn parse(value: Option<&str>) -> Result<Self, AudioError> {
        let value = value.unwrap_or("audio_transcribe");
        match value.trim() {
            "audio_transcribe" => Ok(Self::Transcribe),
            "audio_translate" => Ok(Self::Translate),
            capability @ ("embed" | "text_generate" | "tool_chat" | "agent_spawn" | "web_chat"
            | "decide") => Err(AudioError::BadRequest(format!(
                "{capability} is not an audio capability"
            ))),
            _ => Err(AudioError::BadRequest(format!(
                "Unknown AI capability {value:?}; expected one of: embed, audio_transcribe, audio_translate, text_generate, tool_chat, agent_spawn, web_chat, decide"
            ))),
        }
    }

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Transcribe => "transcribe",
            Self::Translate => "translate",
        }
    }

    fn capability(self) -> &'static str {
        match self {
            Self::Transcribe => "audio_transcribe",
            Self::Translate => "audio_translate",
        }
    }

    pub(super) fn provider_path(self) -> &'static str {
        match self {
            Self::Transcribe => "transcriptions",
            Self::Translate => "translations",
        }
    }

    fn failure_label(self) -> &'static str {
        match self {
            Self::Transcribe => "Transcription",
            Self::Translate => "Translation",
        }
    }
}

struct Binding<'a> {
    provider: &'a str,
    model: &'a str,
    url: &'a str,
    timeout: Duration,
    transcribe: bool,
    translate: bool,
    key: Option<String>,
}

impl Binding<'_> {
    fn supports(&self, task: Task) -> bool {
        match task {
            Task::Transcribe => self.transcribe,
            Task::Translate => self.translate,
        }
    }
}

pub(super) fn remote_available(values: &Map<String, Value>, task: Task) -> bool {
    binding_values(values)
        .iter()
        .filter_map(binding)
        .any(|binding| binding.supports(task))
}

fn binding_values(values: &Map<String, Value>) -> &[Value] {
    values
        .get(BINDINGS)
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

fn binding(value: &Value) -> Option<Binding<'_>> {
    let timeout = value["timeout_seconds"].as_f64().unwrap_or(120.0);
    let timeout = Duration::try_from_secs_f64(timeout).ok()?;
    Some(Binding {
        provider: value["provider"]
            .as_str()
            .filter(|id| !id.trim().is_empty())?,
        model: value["model"].as_str().filter(|id| !id.trim().is_empty())?,
        url: value["url"].as_str().filter(|url| !url.trim().is_empty())?,
        timeout: (!timeout.is_zero()).then_some(timeout)?,
        transcribe: value["transcription_enabled"].as_bool().unwrap_or(true),
        translate: value["translation_enabled"].as_bool().unwrap_or(true),
        key: None,
    })
}

async fn resolve_bindings<'a>(
    values: &'a Map<String, Value>,
    context: &FamilyContext,
) -> Result<Vec<Binding<'a>>, AudioError> {
    let mut store = None;
    let mut resolved = Vec::new();
    for value in binding_values(values) {
        let mut binding = binding(value).ok_or(AudioError::Unavailable)?;
        if !value["api_key"].is_null() {
            let Some(name) = value["api_key"].as_str().and_then(secret_name) else {
                return Err(AudioError::SecretUnavailable);
            };
            if store.is_none() {
                let pool = context.serve_pool().ok_or(AudioError::SecretUnavailable)?;
                store = Some(SecretStore::new(pool, context.home().to_owned()));
            }
            let secrets = store.as_ref().ok_or(AudioError::SecretUnavailable)?;
            let key = secrets
                .secret(name)
                .await
                .map_err(|_| AudioError::SecretUnavailable)?
                .filter(|key| !key.is_empty())
                .ok_or(AudioError::SecretUnavailable)?;
            binding.key = Some(key);
        }
        resolved.push(binding);
    }
    Ok(resolved)
}

fn secret_name(value: &str) -> Option<&str> {
    let name = value.strip_prefix("$secret:")?;
    let mut bytes = name.bytes();
    let first = bytes.next()?;
    ((first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_'))
    .then_some(name)
}

pub(super) async fn execute(
    context: &FamilyContext,
    values: &Map<String, Value>,
    form: AudioForm,
    file: AudioFile,
) -> Result<Value, AudioError> {
    let bindings = resolve_bindings(values, context).await?;
    let task = Task::parse(form.capability.as_deref())?;
    let provider = form.provider.as_deref();
    let model = form.model.as_deref();
    let bytes = file.bytes.len();
    let content_type = file.content_type.clone();

    let local_model = values
        .get("voice.whisper_model_size")
        .and_then(Value::as_str)
        .unwrap_or("base");
    let use_local = values.get("voice.enabled").and_then(Value::as_bool) == Some(true)
        && values
            .get("voice.stt_enabled")
            .and_then(Value::as_bool)
            .unwrap_or(true)
        && provider.is_none_or(|name| provider_matches(name, "whisper"))
        && model.is_none_or(|model| model == local_model);
    let mut local_failed = false;
    if use_local && let Some(engine) = context.extension::<Arc<dyn SttEngine>>() {
        if engine.is_available() {
            match local_audio(engine.as_ref().as_ref(), values, task, &file, &form).await {
                Ok(output) => {
                    return Ok(result(
                        output,
                        task,
                        "whisper",
                        local_model,
                        bytes,
                        &content_type,
                    ));
                }
                Err(SttError::Unavailable) => local_failed = true,
                Err(SttError::Timeout) => return Err(AudioError::Timeout(task)),
                Err(SttError::Failed) => return Err(AudioError::Upstream(task)),
                Err(SttError::InvalidAudio) => {
                    return Err(AudioError::BadRequest(
                        "Audio is too short or invalid".into(),
                    ));
                }
            }
        } else {
            local_failed = true;
        }
    }

    let matching = || {
        bindings.iter().filter(|binding| {
            provider.is_none_or(|name| provider_matches(name, binding.provider))
                && (provider.is_some() || model.is_none_or(|model| model == binding.model))
        })
    };
    let Some(binding) = matching().find(|binding| binding.supports(task)) else {
        let disabled = matching().next().is_some();
        return Err(AudioError::Selection {
            task,
            provider: form.provider,
            model: form.model,
            disabled,
            local_failed,
        });
    };
    let model = model.unwrap_or(binding.model);
    let output = openai::execute(AudioRequest {
        endpoint: binding.url,
        timeout: binding.timeout,
        key: binding.key.as_deref(),
        task,
        model,
        language: form.language.as_deref(),
        prompt: form.prompt.as_deref(),
        file,
    })
    .await
    .map_err(|_| AudioError::Upstream(task))?;
    Ok(result(
        output,
        task,
        binding.provider,
        model,
        bytes,
        &content_type,
    ))
}

fn provider_matches(requested: &str, configured: &str) -> bool {
    requested.trim().to_lowercase() == configured.trim().to_lowercase()
}

async fn local_audio(
    engine: &dyn SttEngine,
    values: &Map<String, Value>,
    task: Task,
    file: &AudioFile,
    form: &AudioForm,
) -> Result<AudioOutput, SttError> {
    let duration = values
        .get("voice.transcription_timeout_seconds")
        .and_then(Value::as_f64)
        .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
        .filter(|duration| !duration.is_zero())
        .unwrap_or(Duration::from_secs(120));
    let deadline = Instant::now()
        .checked_add(duration)
        .ok_or(SttError::Timeout)?;
    let engine_task = match task {
        Task::Transcribe => TranscriptionTask::Transcribe,
        Task::Translate => TranscriptionTask::Translate,
    };
    let output = tokio::time::timeout_at(
        deadline.into(),
        engine.transcribe(TranscribeRequest {
            audio: &file.bytes,
            mime_type: &file.content_type,
            task: engine_task,
            language: form.language.as_deref(),
            prompt: form.prompt.as_deref(),
            deadline,
        }),
    )
    .await
    .map_err(|_| SttError::Timeout)??;
    let segments = output
        .segments
        .into_iter()
        .map(|segment| json!({"text": segment.text, "start": segment.start, "end": segment.end}))
        .collect();
    Ok(AudioOutput {
        text: output.text,
        segments,
        language: output.language,
        task: match output.task {
            TranscriptionTask::Transcribe => Task::Transcribe.name(),
            TranscriptionTask::Translate => Task::Translate.name(),
        }
        .into(),
    })
}

fn result(
    output: AudioOutput,
    task: Task,
    provider: &str,
    model: &str,
    bytes: usize,
    content_type: &str,
) -> Value {
    json!({
        "text": output.text,
        "segments": output.segments,
        "language": output.language,
        "task": output.task,
        "bytes": bytes,
        "content_type": content_type,
        "capability": task.capability(),
        "provider": provider,
        "model": model,
    })
}

pub(super) enum AudioError {
    BadRequest(String),
    SecretUnavailable,
    Unavailable,
    Selection {
        task: Task,
        provider: Option<String>,
        model: Option<String>,
        disabled: bool,
        local_failed: bool,
    },
    Timeout(Task),
    Upstream(Task),
}

impl AudioError {
    pub(super) fn reply(self) -> (StatusCode, Value) {
        match self {
            Self::BadRequest(message) => (
                StatusCode::BAD_REQUEST,
                json!({"error": message, "text": ""}),
            ),
            Self::SecretUnavailable => (
                StatusCode::BAD_REQUEST,
                json!({"error": "Voice API key secret is unavailable", "text": ""}),
            ),
            Self::Unavailable => (
                StatusCode::SERVICE_UNAVAILABLE,
                json!({"error": "Voice not enabled", "text": ""}),
            ),
            Self::Timeout(task) => (
                StatusCode::GATEWAY_TIMEOUT,
                json!({"error": format!("{} timed out", task.failure_label()), "text": ""}),
            ),
            Self::Upstream(task) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": format!("{} failed", task.failure_label()), "text": ""}),
            ),
            Self::Selection {
                task,
                provider,
                model,
                disabled,
                local_failed,
            } => {
                let capability = task.capability();
                let (status, code, reason) = if local_failed {
                    (
                        StatusCode::SERVICE_UNAVAILABLE,
                        "provider_unavailable",
                        "Whisper is unavailable".into(),
                    )
                } else if disabled {
                    (
                        StatusCode::BAD_REQUEST,
                        "capability_unavailable",
                        format!("{capability} is disabled for this OpenAI-compatible binding."),
                    )
                } else {
                    (
                        StatusCode::BAD_REQUEST,
                        "capability_unavailable",
                        format!("No available binding for {capability}"),
                    )
                };
                let mut message = reason.clone();
                if !local_failed {
                    if let Some(provider) = &provider {
                        message.push_str(&format!(" (provider={provider})"));
                    }
                    if let Some(model) = &model {
                        message.push_str(&format!(" (model={model})"));
                    }
                }
                (
                    status,
                    json!({
                        "error": message, "text": "", "code": code, "capability": capability,
                        "provider": provider, "model": model, "reason": reason,
                    }),
                )
            }
        }
    }
}

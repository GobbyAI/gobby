//! One OpenAI-compatible audio request to a configured destination.

use std::time::Duration;

use reqwest::multipart::{Form, Part};
use reqwest::{Client, Url, redirect};
use serde_json::{Value, json};

use super::audio::Task;
use super::upload::AudioFile;

const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

pub(super) struct AudioRequest<'a> {
    pub endpoint: &'a str,
    pub timeout: Duration,
    pub key: Option<&'a str>,
    pub task: Task,
    pub model: &'a str,
    pub language: Option<&'a str>,
    pub prompt: Option<&'a str>,
    pub file: AudioFile,
}

pub(super) struct AudioOutput {
    pub text: String,
    pub segments: Vec<Value>,
    pub language: Option<String>,
    pub task: String,
}

// Keep provider diagnostics out of the public route error.
pub(super) struct UpstreamError;

pub(super) async fn execute(request: AudioRequest<'_>) -> Result<AudioOutput, UpstreamError> {
    let url = endpoint(request.endpoint, request.task.provider_path())?;
    let client = Client::builder()
        .redirect(redirect::Policy::none())
        .timeout(request.timeout)
        .build()
        .map_err(|_| UpstreamError)?;
    let part = Part::bytes(request.file.bytes)
        .file_name(if request.file.filename.is_empty() {
            "audio.webm".into()
        } else {
            request.file.filename
        })
        .mime_str(&request.file.content_type)
        .map_err(|_| UpstreamError)?;
    let mut form = Form::new()
        .part("file", part)
        .text("model", request.model.to_owned())
        .text("response_format", "verbose_json");
    if let (Task::Transcribe, Some(language)) = (request.task, request.language) {
        form = form.text("language", language.to_owned());
    }
    if let Some(prompt) = request.prompt {
        form = form.text("prompt", prompt.to_owned());
    }
    let mut outgoing = client.post(url).multipart(form);
    if let Some(key) = request.key {
        outgoing = outgoing.bearer_auth(key);
    }
    let mut reply = outgoing.send().await.map_err(|_| UpstreamError)?;
    if !reply.status().is_success() {
        return Err(UpstreamError);
    }
    let mut body = Vec::new();
    while let Some(chunk) = reply.chunk().await.map_err(|_| UpstreamError)? {
        if chunk.len() > MAX_RESPONSE_BYTES.saturating_sub(body.len()) {
            return Err(UpstreamError);
        }
        body.extend_from_slice(&chunk);
    }
    let response: Value = serde_json::from_slice(&body).map_err(|_| UpstreamError)?;
    let text = response["text"].as_str().ok_or(UpstreamError)?.to_owned();
    let segments = response["segments"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|segment| {
            let text = segment["text"].as_str()?;
            Some(json!({
                "text": text,
                "start": segment["start"].as_f64(),
                "end": segment["end"].as_f64(),
            }))
        })
        .collect();
    let language = response["language"].as_str().map(str::to_owned);
    let task = response["task"]
        .as_str()
        .filter(|task| !task.is_empty())
        .unwrap_or(request.task.name())
        .to_owned();
    Ok(AudioOutput {
        text,
        segments,
        language,
        task,
    })
}

fn endpoint(base: &str, path: &str) -> Result<Url, UpstreamError> {
    let mut url = Url::parse(base.trim_end_matches('/')).map_err(|_| UpstreamError)?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(UpstreamError);
    }
    url.path_segments_mut()
        .map_err(|_| UpstreamError)?
        .pop_if_empty()
        .extend(["audio", path]);
    Ok(url)
}

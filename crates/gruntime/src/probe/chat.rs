//! The chat-completions probes: a port of `gobby.llm.local_provider_adapters` and of the
//! vLLM catalog lookup in `gobby.agents.local_model`.

use std::collections::BTreeSet;
use std::error::Error;
use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use openssl::x509::X509;
use reqwest::header::{AUTHORIZATION, HeaderValue, LOCATION};
use reqwest::redirect::Policy;
use reqwest::{Certificate, ClientBuilder, RequestBuilder, StatusCode, Url};
use serde_json::{Value, json};

use super::{
    Failure, ProbeEndpoint, ProbeImage, TEXT_PROMPT, TEXT_TOKEN, VISION_PROMPT, member,
    shown_hiding, text_member, truthy,
};
use crate::json::{self, Json};
use crate::pystr;

const MAX_TOKENS: u32 = 64;
const MAX_REDIRECTS: usize = 20;
const SDK_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const SDK_READ_TIMEOUT: Duration = Duration::from_secs(120);
const NATIVE_TIMEOUT: Duration = Duration::from_secs(300);
const CATALOG_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_SYSTEM: &str = "You are a helpful assistant.";

/// The wire format of an endpoint, with the URL its requests go to.
enum Provider {
    /// The OpenAI SDK's format, which vLLM serves too.
    OpenAi(String),
    LmStudio(String),
    Ollama(String),
}

/// The client of one chat-completions endpoint, with the model that its probes name.
pub(super) struct Adapter<'a> {
    endpoint: &'a ProbeEndpoint,
    provider: Provider,
    client: reqwest::Client,
    model: String,
}

impl<'a> Adapter<'a> {
    /// Resolves the model, which asks a vLLM endpoint for its catalog.
    pub(super) async fn open(endpoint: &'a ProbeEndpoint) -> Result<Self, Failure> {
        let base = &endpoint.api_base;
        let model = if endpoint.protocol == "vllm" {
            served_model(endpoint).await?
        } else {
            endpoint.model.clone()
        };
        let provider = match endpoint.protocol.as_str() {
            "openai-compatible" => Provider::OpenAi(completions_url(base)),
            "vllm" => Provider::OpenAi(completions_url(&vllm_api_base(base))),
            "lmstudio" => Provider::LmStudio(format!("{}/api/v1/chat", origin(base))),
            "ollama" => Provider::Ollama(format!("{}/api/chat", origin(base))),
            other => {
                return Err(format!("Unsupported generation endpoint protocol: {other}"));
            }
        };
        let client = match provider {
            Provider::OpenAi(_) => client(
                SDK_CONNECT_TIMEOUT,
                SDK_READ_TIMEOUT,
                Policy::limited(MAX_REDIRECTS),
            ),
            _ => client(NATIVE_TIMEOUT, NATIVE_TIMEOUT, Policy::none()),
        }?;
        Ok(Self {
            endpoint,
            provider,
            client,
            model,
        })
    }

    pub(super) fn model(&self) -> &str {
        &self.model
    }

    pub(super) async fn probe_text(&self) -> Result<(), Failure> {
        let reply = self.generate(TEXT_PROMPT, DEFAULT_SYSTEM, None).await?;
        if reply.contains(TEXT_TOKEN) {
            return Ok(());
        }
        Err("Chat-completions text probe returned an unexpected response".to_owned())
    }

    pub(super) async fn probe_json(&self) -> Result<(), Failure> {
        const PROMPT: &str = r#"Reply with JSON {"ok": true} and nothing else."#;
        const SYSTEM: &str = "You are a helpful assistant. Respond with valid JSON.";
        let reply = match &self.provider {
            Provider::OpenAi(url) => {
                let mut body = self.completion(json!(PROMPT), SYSTEM);
                body["response_format"] = json!({"type": "json_object"});
                completion_text(&self.complete(url, &body).await?)?
            }
            Provider::LmStudio(_) => self.generate(PROMPT, SYSTEM, None).await?,
            Provider::Ollama(url) => {
                let mut body = self.ollama_chat(PROMPT, SYSTEM, None);
                body["format"] = json!("json");
                ollama_text(&self.ollama_answer(url, &body).await?)
            }
        };
        match parse_reply(&reply)? {
            Json::Object(_) => Ok(()),
            _ => Err("Chat-completions JSON probe returned a non-object".to_owned()),
        }
    }

    pub(super) async fn probe_tools(&self) -> Result<(), Failure> {
        let Provider::OpenAi(url) = &self.provider else {
            return Err("Endpoint adapter has no client for tool probing".to_owned());
        };
        let body = json!({
            "model": self.model,
            "messages": [{"role": "user", "content": "Call gobby_probe_tool now."}],
            "tools": [{
                "type": "function",
                "function": {
                    "name": "gobby_probe_tool",
                    "description": "Report that the tool-call probe succeeded.",
                    "parameters": {
                        "type": "object",
                        "properties": {},
                        "additionalProperties": false,
                    },
                },
            }],
            "tool_choice": {"type": "function", "function": {"name": "gobby_probe_tool"}},
            "max_tokens": MAX_TOKENS,
        });
        let answer = self.complete(url, &body).await?;
        if member(first_message(&answer)?, "tool_calls").is_some_and(truthy) {
            return Ok(());
        }
        Err("Chat-completions tool probe returned no tool call".to_owned())
    }

    pub(super) async fn probe_vision(&self) -> Result<(), Failure> {
        let image = ProbeImage::random()?;
        let reply = self
            .generate(VISION_PROMPT, "You are a vision assistant.", Some(&image))
            .await?;
        image.check_reply("Chat-completions", &reply, self.endpoint.api_key.as_deref())
    }

    /// Returns the model's words. The SDK's format has no blank answer.
    async fn generate(
        &self,
        prompt: &str,
        system: &str,
        image: Option<&ProbeImage>,
    ) -> Result<String, Failure> {
        let encoded = image.map(|image| STANDARD.encode(&image.png));
        let data_url = encoded
            .as_ref()
            .map(|encoded| format!("data:image/png;base64,{encoded}"));
        match &self.provider {
            Provider::OpenAi(url) => {
                let content = match data_url {
                    Some(data_url) => json!([
                        {"type": "image_url", "image_url": {"url": data_url}},
                        {"type": "text", "text": prompt},
                    ]),
                    None => json!(prompt),
                };
                let body = self.completion(content, system);
                let reply = completion_text(&self.complete(url, &body).await?)?;
                if pystr::strip(&reply).is_empty() {
                    return Err(format!(
                        "OpenAI-compatible provider at {} using model {} returned blank content",
                        pystr::repr(&self.endpoint.api_base),
                        pystr::repr(&self.model)
                    ));
                }
                Ok(reply)
            }
            Provider::LmStudio(url) => {
                let input = match data_url {
                    Some(data_url) => json!([
                        {"type": "image", "data_url": data_url},
                        {"type": "message", "content": prompt},
                    ]),
                    None => json!(prompt),
                };
                let body = json!({
                    "model": self.model,
                    "input": input,
                    "system_prompt": system,
                    "stream": false,
                    "store": false,
                    "max_output_tokens": MAX_TOKENS,
                });
                let request = authorized(self.client.post(url), self.endpoint)?.json(&body);
                let key = self.endpoint.api_key.as_deref().unwrap_or_default();
                Ok(lmstudio_text(
                    &native_answer(request, "LM Studio").await?,
                    key,
                ))
            }
            Provider::Ollama(url) => {
                let body = self.ollama_chat(prompt, system, encoded);
                Ok(ollama_text(&self.ollama_answer(url, &body).await?))
            }
        }
    }

    fn completion(&self, content: Value, system: &str) -> Value {
        json!({
            "model": self.model,
            "messages": [
                {"role": "system", "content": system},
                {"role": "user", "content": content},
            ],
            "max_tokens": MAX_TOKENS,
        })
    }

    async fn complete(&self, url: &str, body: &Value) -> Result<Json, Failure> {
        let request = authorized(self.client.post(url), self.endpoint)?.json(body);
        let answer = exchange(request).await.map_err(transport_text)?;
        if !answer.status.is_success() {
            let key = self.endpoint.api_key.as_deref().unwrap_or_default();
            return Err(sdk_status_text(answer.status, &answer.body, key));
        }
        json::parse(&answer.body).map_err(|error| error.to_string())
    }

    fn ollama_chat(&self, prompt: &str, system: &str, image: Option<String>) -> Value {
        let mut user = json!({"role": "user", "content": prompt});
        if let Some(image) = image {
            user["images"] = json!([image]);
        }
        json!({
            "model": self.model,
            "messages": [{"role": "system", "content": system}, user],
            "stream": false,
            "keep_alive": -1,
            "options": {"num_predict": MAX_TOKENS},
        })
    }

    /// Ollama's requests carry no key.
    async fn ollama_answer(&self, url: &str, body: &Value) -> Result<Json, Failure> {
        native_answer(self.client.post(url).json(body), "Ollama").await
    }
}

fn client(
    connect: Duration,
    read: Duration,
    redirects: Policy,
) -> Result<reqwest::Client, Failure> {
    trusted(reqwest::Client::builder())?
        .connect_timeout(connect)
        .read_timeout(read)
        .redirect(redirects)
        .build()
        .map_err(transport_text)
}

/// Trusts what Python's HTTP library trusts: the certificates in `SSL_CERT_FILE` when it is
/// set, else the ones OpenSSL's lookup can find in the `SSL_CERT_DIR` directories, else the
/// bundled roots. Both are read from this process's environment, as the proxy is.
fn trusted(builder: ClientBuilder) -> Result<ClientBuilder, Failure> {
    let set = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
    let certificates = if let Some(file) = set("SSL_CERT_FILE") {
        let file = PathBuf::from(file);
        let pem = std::fs::read(&file)
            .map_err(|error| format!("Cannot read SSL_CERT_FILE {}: {error}", file.display()))?;
        Certificate::from_pem_bundle(&pem)
            .map_err(|error| format!("Cannot load certificates from {}: {error}", file.display()))?
    } else if let Some(directories) = set("SSL_CERT_DIR") {
        std::env::split_paths(&directories)
            .flat_map(|directory| hashed(&directory))
            .collect()
    } else {
        return Ok(builder);
    };
    let mut builder = builder.tls_built_in_root_certs(false);
    for certificate in certificates {
        builder = builder.add_root_certificate(certificate);
    }
    Ok(builder)
}

/// The certificates that OpenSSL's directory lookup (`crypto/x509/by_dir.c`) can find in
/// `directory`. For each subject hash that names a file there, it reads `<hash>.0`,
/// `<hash>.1`, ... up to the first file that is missing or holds no certificate, and finds
/// only the certificates whose subject has that hash. A directory that cannot be listed
/// holds none.
fn hashed(directory: &Path) -> Vec<Certificate> {
    let hashes: BTreeSet<String> = std::fs::read_dir(directory)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            entry
                .file_name()
                .to_str()
                .and_then(subject_hash)
                .map(str::to_owned)
        })
        .collect();
    let mut certificates = Vec::new();
    for hash in hashes {
        for index in 0_u32.. {
            let Some(found) = std::fs::read(directory.join(format!("{hash}.{index}")))
                .ok()
                .and_then(|pem| X509::stack_from_pem(&pem).ok())
                .filter(|found| !found.is_empty())
            else {
                break;
            };
            certificates.extend(
                found
                    .iter()
                    .filter(|certificate| {
                        format!("{:08x}", certificate.subject_name_hash()) == hash
                    })
                    .filter_map(|certificate| certificate.to_der().ok())
                    .filter_map(|der| Certificate::from_der(&der).ok()),
            );
        }
    }
    certificates
}

/// The subject hash in `name`, when it is one with a sequence number, as `c_rehash` names
/// files.
fn subject_hash(name: &str) -> Option<&str> {
    let (hash, number) = name.split_once('.')?;
    let named = hash.len() == 8
        && hash
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        && !number.is_empty()
        && number.bytes().all(|byte| byte.is_ascii_digit());
    named.then_some(hash)
}

/// Adds the endpoint's key, and no header for a keyless endpoint.
fn authorized(
    request: RequestBuilder,
    endpoint: &ProbeEndpoint,
) -> Result<RequestBuilder, Failure> {
    let Some(key) = endpoint.api_key.as_deref().filter(|key| !key.is_empty()) else {
        return Ok(request);
    };
    let mut value = HeaderValue::from_str(&format!("Bearer {key}"))
        .map_err(|_| "The API key cannot be sent in a header".to_owned())?;
    value.set_sensitive(true);
    Ok(request.header(AUTHORIZATION, value))
}

struct HttpAnswer {
    status: StatusCode,
    url: Url,
    location: Option<String>,
    body: Vec<u8>,
}

async fn exchange(request: RequestBuilder) -> Result<HttpAnswer, reqwest::Error> {
    let response = request.send().await?;
    let location = response
        .headers()
        .get(LOCATION)
        .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned());
    Ok(HttpAnswer {
        status: response.status(),
        url: response.url().clone(),
        location,
        body: response.bytes().await?.to_vec(),
    })
}

/// A transport error and its causes, without the URL: a host name could look like an
/// authentication failure.
fn transport_text(error: reqwest::Error) -> Failure {
    let error = error.without_url();
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        text += &format!(": {cause}");
        source = cause.source();
    }
    text
}

/// The text of the SDK's `APIStatusError`, which names the status only when the body is
/// JSON or empty. A JSON body that echoes `key` hides it before its repr.
fn sdk_status_text(status: StatusCode, body: &[u8], key: &str) -> Failure {
    let code = status.as_u16();
    let body = String::from_utf8_lossy(body);
    let body = pystr::strip(&body);
    if body.is_empty() {
        return format!("Error code: {code}");
    }
    match json::parse(body.as_bytes()) {
        Ok(body) => format!("Error code: {code} - {}", shown_hiding(&body, key)),
        Err(_) => body.to_owned(),
    }
}

/// The text of httpx's `raise_for_status`.
fn httpx_status_text(answer: &HttpAnswer) -> Failure {
    let code = answer.status.as_u16();
    let kind = match code / 100 {
        1 => "Informational response",
        3 => "Redirect response",
        4 => "Client error",
        5 => "Server error",
        _ => "Invalid status code",
    };
    let reason = answer.status.canonical_reason().unwrap_or_default();
    let location = match &answer.location {
        Some(location) if matches!(code, 301 | 302 | 303 | 307 | 308) => {
            format!("Redirect location: '{location}'\n")
        }
        _ => String::new(),
    };
    format!(
        "{kind} '{code} {reason}' for url '{}'\n{location}For more information check: \
         https://developer.mozilla.org/en-US/docs/Web/HTTP/Status/{code}",
        answer.url
    )
}

async fn native_answer(request: RequestBuilder, provider: &str) -> Result<Json, Failure> {
    let answer = exchange(request).await.map_err(transport_text)?;
    if !answer.status.is_success() {
        return Err(httpx_status_text(&answer));
    }
    match json::parse(&answer.body).map_err(|error| error.to_string())? {
        answer @ Json::Object(_) => Ok(answer),
        _ => Err(format!("{provider} returned a non-object response")),
    }
}

fn first_message(answer: &Json) -> Result<&Json, Failure> {
    match member(answer, "choices") {
        Some(Json::Array(choices)) => choices.first(),
        _ => None,
    }
    .and_then(|choice| member(choice, "message"))
    .filter(|message| matches!(message, Json::Object(_)))
    .ok_or_else(|| "The endpoint's answer has no message".to_owned())
}

fn completion_text(answer: &Json) -> Result<String, Failure> {
    match member(first_message(answer)?, "content") {
        None | Some(Json::Null) => Ok(String::new()),
        Some(Json::Str(content)) => Ok(content.clone()),
        Some(_) => Err("The endpoint's message content is not text".to_owned()),
    }
}

/// LM Studio's reply text. A content that is no string hides `key` before its repr.
fn lmstudio_text(answer: &Json, key: &str) -> String {
    if let Some(Json::Array(output)) = member(answer, "output") {
        return output
            .iter()
            .filter(|item| text_member(item, "type") == Some("message"))
            .filter_map(|item| member(item, "content").filter(|content| truthy(content)))
            .map(|content| shown_hiding(content, key))
            .collect();
    }
    ["content", "text", "response"]
        .into_iter()
        .find_map(|name| text_member(answer, name))
        .unwrap_or_default()
        .to_owned()
}

fn ollama_text(answer: &Json) -> String {
    member(answer, "message")
        .and_then(|message| text_member(message, "content"))
        .or_else(|| text_member(answer, "response"))
        .unwrap_or_default()
        .to_owned()
}

fn parse_reply(reply: &str) -> Result<Json, Failure> {
    if reply.is_empty() {
        return Err("Empty response from local LLM".to_owned());
    }
    json::parse(without_fences(reply).as_bytes())
        .map_err(|error| format!("Failed to parse local LLM response as JSON: {error}"))
}

/// The text inside a Markdown code fence, or the whole stripped text.
fn without_fences(reply: &str) -> String {
    let stripped = pystr::strip(reply);
    if !stripped.starts_with("```") {
        return stripped.to_owned();
    }
    let is_fence = |line: &&str| pystr::strip(line).starts_with("```");
    let lines = lines(stripped);
    let mut lines = lines.as_slice();
    if lines.first().is_some_and(is_fence) {
        lines = &lines[1..];
    }
    if lines.last().is_some_and(is_fence) {
        lines = &lines[..lines.len() - 1];
    }
    lines.join("\n")
}

/// Python's `str.splitlines`.
fn lines(text: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut rest = text;
    while let Some((end, found)) = rest.char_indices().find(|(_, character)| {
        matches!(
            character,
            '\n'..='\r' | '\u{1c}'..='\u{1e}' | '\u{85}' | '\u{2028}' | '\u{2029}'
        )
    }) {
        lines.push(&rest[..end]);
        let after = &rest[end + found.len_utf8()..];
        rest = match after.strip_prefix('\n') {
            Some(after) if found == '\r' => after,
            _ => after,
        };
    }
    if !rest.is_empty() {
        lines.push(rest);
    }
    lines
}

/// The SDK keeps one slash between its base URL and the path.
fn completions_url(base: &str) -> String {
    format!(
        "{}/chat/completions",
        base.strip_suffix('/').unwrap_or(base)
    )
}

/// The scheme and authority of a URL.
fn origin(base: &str) -> &str {
    let authority = base.find("://").map_or(0, |scheme| scheme + "://".len());
    let end = base[authority..]
        .find(['/', '?', '#'])
        .map_or(base.len(), |end| authority + end);
    &base[..end]
}

/// The base with exactly one `/v1`.
fn vllm_api_base(base: &str) -> String {
    let base = pystr::strip(base).trim_end_matches('/');
    let origin = base
        .strip_suffix("/v1")
        .map_or(base, |origin| origin.trim_end_matches('/'));
    format!("{origin}/v1")
}

/// The model that a vLLM endpoint serves: the named one, or the only one for `auto`.
async fn served_model(endpoint: &ProbeEndpoint) -> Result<String, Failure> {
    let served = served_models(endpoint).await?;
    let requested = pystr::strip(&endpoint.model);
    let listed = if served.is_empty() {
        "(none)".to_owned()
    } else {
        served.join(", ")
    };
    if requested == "auto" {
        let key = endpoint.api_key.as_deref().filter(|key| !key.is_empty());
        return match served.as_slice() {
            // It would be shown as the probed model, where no redaction reaches. Python
            // activates it.
            [only] if key.is_some_and(|key| only.contains(key)) => Err(
                "model: auto found one served vLLM model, and its id holds the API key".to_owned(),
            ),
            [only] => Ok(only.clone()),
            _ => Err(format!(
                "model: auto requires exactly one served vLLM model; found {}: {listed}",
                served.len()
            )),
        };
    }
    if served.iter().any(|model| model == requested) {
        return Ok(requested.to_owned());
    }
    Err(format!(
        "vLLM endpoint at {} does not serve model {}. Served models: {listed}",
        endpoint.api_base,
        pystr::repr(requested)
    ))
}

async fn served_models(endpoint: &ProbeEndpoint) -> Result<Vec<String>, Failure> {
    let base = &endpoint.api_base;
    let url = format!("{}/models", vllm_api_base(base));
    let client = client(CATALOG_TIMEOUT, CATALOG_TIMEOUT, Policy::none())?;
    let answer = exchange(authorized(client.get(&url), endpoint)?)
        .await
        .map_err(|error| {
            if error.is_timeout() {
                format!("Timed out waiting for the vllm endpoint at {base} to answer GET {url}.")
            } else {
                format!(
                    "Cannot connect to local vllm endpoint at {base}: {}",
                    transport_text(error)
                )
            }
        })?;
    if !answer.status.is_success() {
        return Err(format!(
            "Local vllm endpoint returned error: {}",
            answer.status.as_u16()
        ));
    }
    let catalog = json::parse(&answer.body)
        .map_err(|_| format!("vLLM endpoint at {base} returned invalid model catalog JSON"))?;
    let records = ["data", "models"]
        .into_iter()
        .find_map(|name| match member(&catalog, name) {
            Some(Json::Array(records)) => Some(records.as_slice()),
            _ => None,
        })
        .unwrap_or_default();
    let mut models: Vec<String> = Vec::new();
    for record in records {
        let id = ["id", "model", "name"]
            .into_iter()
            .filter_map(|name| text_member(record, name))
            .map(pystr::strip)
            .find(|id| !id.is_empty());
        if let Some(id) = id
            && !models.iter().any(|model| model == id)
        {
            models.push(id.to_owned());
        }
    }
    Ok(models)
}

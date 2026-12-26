//! Probe chains that decide whether a generation endpoint can be activated.
//!
//! A port of `gobby.ai.endpoint_activation`. The text probe decides the activation. The
//! JSON, tools and vision probes only record what the endpoint can do.

#[cfg(unix)]
mod app_server;
mod chat;
pub mod codex;
pub mod tls;

use std::ffi::OsString;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;

use rand::rngs::OsRng;
use rand::seq::SliceRandom;
use regex::Regex;
use tokio::task::JoinHandle;

use crate::json::Json;
use crate::pystr;
use crate::validation::value_repr;

const TEXT_TOKEN: &str = "GOBBY_K3_TEXT_OK";
const TEXT_PROMPT: &str = "Reply with exactly GOBBY_K3_TEXT_OK.";
const VISION_PROMPT: &str = "The attached image is a single solid color. Reply with exactly \
                             one word naming that color: red, green, or blue.";
const ATTEMPTS: usize = 3;
const DEFAULT_RETRY_SECONDS: f64 = 1.0;
const LONGEST_RETRY_SECONDS: f64 = 60.0;
const IMAGE_SIZE: u32 = 64;
/// How many characters of a wrong vision reply its message quotes.
const QUOTED_CHARACTERS: usize = 80;
/// A reply must name the image's color and no other, so a model that never saw the image
/// cannot pass by acknowledging one.
const COLORS: [(&str, [u8; 3]); 3] = [
    ("red", [255, 0, 0]),
    ("green", [0, 255, 0]),
    ("blue", [0, 0, 255]),
];

static TRANSIENT_STATUS: LazyLock<Regex> = LazyLock::new(|| pattern(r"\b(?:429|5\d\d)\b"));
static RETRY_AFTER: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"(?i)retry-after\s*[:=]\s*(\d+(?:\.\d+)?)"));
static AUTHENTICATION: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"(?i)\b(?:401|403)\b|auth(?:entication|orization)?|api key"));

fn pattern(text: &str) -> Regex {
    Regex::new(text).expect("the pattern is a valid literal")
}

/// A validated generation endpoint. It holds the resolved API key, so it has no `Debug`.
#[derive(Clone)]
pub struct ProbeEndpoint {
    pub name: String,
    pub protocol: String,
    pub wire_api: String,
    pub api_base: String,
    pub model: String,
    pub api_key: Option<String>,
    pub tool_chat: bool,
}

/// Waits between two attempts of one probe.
pub type Sleep = Arc<dyn Fn(Duration) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

/// What the chains read from the process. `env` is the base environment that child
/// processes inherit, and `codex` resolves on its `PATH`. `home` is the Gobby home.
#[derive(Clone)]
pub struct Host {
    pub env: Vec<(OsString, OsString)>,
    pub home: PathBuf,
    pub sleep: Sleep,
}

impl Host {
    /// The environment and clock of this process.
    pub fn process(home: PathBuf) -> Self {
        Self {
            env: std::env::vars_os().collect(),
            home,
            sleep: Arc::new(|delay| Box::pin(tokio::time::sleep(delay))),
        }
    }
}

/// What a successful chain found. `probed_tools` is `None` when the endpoint does not
/// offer tool chat. `diagnostics` pairs each degraded probe (`json`, `tools`, `vision`,
/// in that order) with its message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbeOutcome {
    pub probed_model: String,
    pub input_modalities: Vec<String>,
    pub probed_json: bool,
    pub probed_tools: Option<bool>,
    pub diagnostics: Vec<(String, String)>,
}

/// Why the endpoint cannot be activated, in the words of Python's 422 detail.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct ProbeError(pub String);

/// Why one probe failed, in the words of Python's exception. Its patterns decide whether
/// the probe is tried again, so a text is part of the port and not only a message.
type Failure = String;

struct ProbeFailure {
    detail: Failure,
    class: std::borrow::Cow<'static, str>,
}

impl From<Failure> for ProbeFailure {
    fn from(detail: Failure) -> Self {
        Self {
            detail,
            class: "probe failure".into(),
        }
    }
}

/// Probes `endpoint` within `timeout_seconds`.
pub async fn probe(
    host: &Host,
    endpoint: &ProbeEndpoint,
    timeout_seconds: f64,
) -> Result<ProbeOutcome, ProbeError> {
    let responses = endpoint.wire_api == "responses";
    if responses && !cfg!(unix) {
        return Err(ProbeError(
            "Codex Responses endpoint probing is unsupported on this platform".to_owned(),
        ));
    }
    let transport = if responses {
        // Python refuses an unusable key before its deadline starts.
        codex::api_key(endpoint).map_err(ProbeError)?;
        "Responses"
    } else {
        "Chat-completions"
    };
    let cleanup = Cleanup::default();
    let chain = chain(
        host,
        endpoint,
        transport,
        #[cfg(unix)]
        &cleanup,
    );
    // A limit that no `Duration` holds never expires in Python either.
    let Ok(limit) = Duration::try_from_secs_f64(timeout_seconds) else {
        return chain.await;
    };
    // The expired chain is dropped here, which starts ending its processes.
    let result = tokio::time::timeout(limit, chain).await;
    let Ok(result) = result else {
        // Every process the chain started has ended before the timeout reaches the caller,
        // also when the deadline came during a stop (Python leaves that one running).
        cleanup.finish().await;
        return Err(ProbeError(format!(
            "{transport} endpoint activation timed out after {} seconds",
            pystr::format_g(timeout_seconds)
        )));
    };
    result
}

/// The endings of the chain's Codex processes, which a chain's deadline waits for.
#[derive(Clone, Default)]
struct Cleanup(Arc<Mutex<Vec<JoinHandle<()>>>>);

impl Cleanup {
    #[cfg(unix)]
    fn register(&self, ending: JoinHandle<()>) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(ending);
    }

    /// Waits for every ending, including the ones that an ending registers.
    async fn finish(&self) {
        loop {
            let endings =
                std::mem::take(&mut *self.0.lock().unwrap_or_else(PoisonError::into_inner));
            if endings.is_empty() {
                return;
            }
            for ending in endings {
                // An ending only fails with the runtime, which then kills its process.
                let _ = ending.await;
            }
        }
    }
}

async fn chain(
    host: &Host,
    endpoint: &ProbeEndpoint,
    transport: &'static str,
    #[cfg(unix)] cleanup: &Cleanup,
) -> Result<ProbeOutcome, ProbeError> {
    let key = endpoint.api_key.as_deref().unwrap_or_default();
    // A vLLM catalog's ids reach these errors; Python shows them unredacted.
    let client = Client::open(
        endpoint,
        #[cfg(unix)]
        (host, cleanup),
    )
    .await
    .map_err(|failure| ProbeError(redact(&failure, key)))?;

    retry(host, || client.text())
        .await
        .map_err(|failure| activation_error(transport, &redact(&failure.detail, key)))?;

    let mut diagnostics = Vec::new();
    let mut passed = |probe: &str, result: Result<(), ProbeFailure>| {
        let Err(failure) = result else { return true };
        let message = redact(&failure.detail, key);
        tracing::warn!(
            target: "gobby.runtime",
            class = %failure.class,
            "{probe} probe failed; activation continues without it"
        );
        diagnostics.push((probe.to_owned(), message));
        false
    };
    let probed_json = passed("json", retry(host, || client.json()).await);
    let probed_tools = if endpoint.tool_chat {
        Some(passed("tools", retry(host, || client.tools()).await))
    } else {
        None
    };
    let mut input_modalities = vec!["text".to_owned()];
    if passed("vision", retry(host, || client.vision()).await) {
        input_modalities.push("image".to_owned());
    }
    Ok(ProbeOutcome {
        probed_model: client.model().to_owned(),
        input_modalities,
        probed_json,
        probed_tools,
        diagnostics,
    })
}

/// The transport that an endpoint's probes use.
enum Client<'a> {
    #[cfg(unix)]
    Codex(codex::Codex<'a>),
    Chat(chat::Adapter<'a>),
}

impl<'a> Client<'a> {
    async fn open(
        endpoint: &'a ProbeEndpoint,
        #[cfg(unix)] (host, cleanup): (&'a Host, &Cleanup),
    ) -> Result<Self, Failure> {
        #[cfg(unix)]
        if endpoint.wire_api == "responses" {
            return Ok(Self::Codex(codex::Codex::new(
                host,
                endpoint,
                cleanup.clone(),
            )?));
        }
        Ok(Self::Chat(chat::Adapter::open(endpoint).await?))
    }

    fn model(&self) -> &str {
        match self {
            #[cfg(unix)]
            Self::Codex(codex) => codex.model(),
            Self::Chat(adapter) => adapter.model(),
        }
    }

    async fn text(&self) -> Result<(), ProbeFailure> {
        match self {
            #[cfg(unix)]
            Self::Codex(codex) => codex.probe_text().await.map_err(ProbeFailure::from),
            Self::Chat(adapter) => adapter.probe_text().await,
        }
    }

    async fn json(&self) -> Result<(), ProbeFailure> {
        match self {
            #[cfg(unix)]
            Self::Codex(codex) => codex.probe_json().await.map_err(ProbeFailure::from),
            Self::Chat(adapter) => adapter.probe_json().await,
        }
    }

    async fn tools(&self) -> Result<(), ProbeFailure> {
        match self {
            #[cfg(unix)]
            Self::Codex(codex) => app_server::probe_tools(codex)
                .await
                .map_err(ProbeFailure::from),
            Self::Chat(adapter) => adapter.probe_tools().await,
        }
    }

    async fn vision(&self) -> Result<(), ProbeFailure> {
        match self {
            #[cfg(unix)]
            Self::Codex(codex) => app_server::probe_vision(codex)
                .await
                .map_err(ProbeFailure::from),
            Self::Chat(adapter) => adapter.probe_vision().await,
        }
    }
}

/// Runs one probe again after a transient HTTP status, which only its failure text shows.
async fn retry<F>(host: &Host, operation: impl Fn() -> F) -> Result<(), ProbeFailure>
where
    F: Future<Output = Result<(), ProbeFailure>>,
{
    for _ in 1..ATTEMPTS {
        match operation().await {
            Err(failure) if TRANSIENT_STATUS.is_match(&failure.detail) => {
                (host.sleep)(retry_delay(&failure.detail)).await;
            }
            result => return result,
        }
    }
    operation().await
}

fn retry_delay(failure: &str) -> Duration {
    let seconds = RETRY_AFTER
        .captures(failure)
        .and_then(|captures| captures[1].parse::<f64>().ok())
        .unwrap_or(DEFAULT_RETRY_SECONDS);
    Duration::from_secs_f64(seconds.min(LONGEST_RETRY_SECONDS))
}

fn redact(message: &str, key: &str) -> String {
    if key.is_empty() {
        return message.to_owned();
    }
    message.replace(key, "[REDACTED]")
}

fn activation_error(transport: &str, message: &str) -> ProbeError {
    ProbeError(if AUTHENTICATION.is_match(message) {
        format!("{transport} endpoint authentication failed; verify the configured secret")
    } else {
        format!("{transport} endpoint activation failed: {message}")
    })
}

/// A solid square of one probe color.
struct ProbeImage {
    color: &'static str,
    png: Vec<u8>,
}

impl ProbeImage {
    fn random() -> Result<Self, Failure> {
        let (color, rgb) = COLORS
            .choose(&mut OsRng)
            .expect("the list of colors is not empty");
        let mut png = Vec::new();
        let mut encoder = png::Encoder::new(&mut png, IMAGE_SIZE, IMAGE_SIZE);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_filter(png::FilterType::NoFilter);
        let pixels = rgb.repeat((IMAGE_SIZE * IMAGE_SIZE) as usize);
        encoder
            .write_header()
            .and_then(|mut writer| writer.write_image_data(&pixels))
            .map_err(|error| error.to_string())?;
        Ok(Self { color, png })
    }

    /// Refuses a reply that does not name this image's color, and only that one. The quote
    /// hides `key` before it is cut, so no part of the key survives the cut (Python cuts
    /// first).
    fn check_reply(&self, transport: &str, reply: &str, key: Option<&str>) -> Result<(), Failure> {
        let redacted = redact(reply, key.unwrap_or_default());
        let quoted = pystr::strip(&redacted);
        if quoted.is_empty() {
            return Err(format!("{transport} vision probe returned no text"));
        }
        let lowered = pystr::lower(reply);
        let mut named = lowered
            .split(|character: char| !character.is_ascii_lowercase())
            .filter(|word| COLORS.iter().any(|(color, _)| color == word))
            .peekable();
        if named.peek().is_some() && named.all(|word| word == self.color) {
            return Ok(());
        }
        let quoted: String = quoted.chars().take(QUOTED_CHARACTERS).collect();
        Err(format!(
            "{transport} vision probe did not identify the {} image (reply: {})",
            self.color,
            pystr::repr(&quoted)
        ))
    }
}

/// `value.get(name)` of a JSON object, and `None` for any other value.
fn member<'a>(value: &'a Json, name: &str) -> Option<&'a Json> {
    let Json::Object(members) = value else {
        return None;
    };
    members
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value)
}

/// A member that holds a string.
fn text_member<'a>(value: &'a Json, name: &str) -> Option<&'a str> {
    match member(value, name) {
        Some(Json::Str(text)) => Some(text),
        _ => None,
    }
}

/// Python's truth value of a decoded JSON value.
fn truthy(value: &Json) -> bool {
    match value {
        Json::Null => false,
        Json::Bool(value) => *value,
        Json::Int(digits) => digits != "0",
        Json::Float(number) => *number != 0.0,
        Json::Str(text) => !text.is_empty(),
        Json::Array(items) => !items.is_empty(),
        Json::Object(members) => !members.is_empty(),
    }
}

/// Python's `str` of a decoded JSON value.
#[cfg(unix)]
fn shown(value: &Json) -> String {
    match value {
        Json::Str(text) => text.clone(),
        other => value_repr(other),
    }
}

/// `value` with `key` hidden in every string and member name. A repr escapes the quotes and
/// backslashes in a key, so a rendered value hides it only when this runs first (Python
/// renders first).
fn redacted(value: &Json, key: &str) -> Json {
    match value {
        Json::Str(text) => Json::Str(redact(text, key)),
        Json::Array(items) => Json::Array(items.iter().map(|item| redacted(item, key)).collect()),
        Json::Object(members) => Json::Object(
            members
                .iter()
                .map(|(name, member)| (redact(name, key), redacted(member, key)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Display a value from the endpoint, which can echo `key`. A string is shown as it is,
/// for the key's literal redaction later; anything else is hidden before its repr.
fn shown_hiding(value: &Json, key: &str) -> String {
    match value {
        Json::Str(text) => text.clone(),
        other => value_repr(&redacted(other, key)),
    }
}

#[cfg(unix)]
fn object<const N: usize>(members: [(&str, Json); N]) -> Json {
    Json::Object(
        members
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value))
            .collect(),
    )
}

fn string(text: impl Into<String>) -> Json {
    Json::Str(text.into())
}

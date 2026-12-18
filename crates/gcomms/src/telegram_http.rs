//! Calls to the Telegram Bot API: the client, its retries and its errors (Python's
//! `TelegramAdapter._post_json` and `BaseChannelAdapter._retry_request` in
//! `src/gobby/communications/adapters/`), file downloads included. Nothing calls it yet.

use std::error::Error;
use std::io;
use std::pin::{Pin, pin};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll, ready};
use std::time::Duration;

use chrono::{DateTime, Utc};
use http_body::{Body as HttpBody, Frame, SizeHint};
use reqwest::header::RETRY_AFTER;
use reqwest::multipart::Form;
use reqwest::redirect::Policy;
use reqwest::{Client, Proxy, RequestBuilder, Response, Url};
use serde_json::{Map, Value};
use tokio::time::Instant;
use unicode_properties::{GeneralCategory, UnicodeGeneralCategory};

/// The only API root a channel may use; tests pass a loopback one.
pub const TELEGRAM_API_ROOT: &str = "https://api.telegram.org";

/// The limit on each phase of a request: connecting, and each silence while sending or
/// reading, as Python's client gives with `httpx` `timeout=30.0`. A request has no total
/// limit, so a long upload or download that keeps moving is never cut off.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// The most bytes of a request body handed on at once, so sending marks progress as the
/// connection takes the body rather than once for a whole file.
const SEND_PIECE_BYTES: usize = 64 * 1024;

/// A piece of a request or response body.
type Chunk = <reqwest::Body as HttpBody>::Data;

/// The longest wait a retry sits out. A longer one goes back to the caller.
pub const MAX_RETRY_WAIT: Duration = Duration::from_secs(120);

const MAX_RETRIES: u32 = 3;

/// The longest answer that is read; Python reads any length. A downloaded file is not an
/// answer: its caller reads it within the caller's own cap.
const MAX_ANSWER_BYTES: usize = 8 * 1024 * 1024;

/// The most characters of Telegram's reason an error keeps.
const MAX_DESCRIPTION_CHARS: usize = 500;

/// A failed call. No message or field holds the bot token or the proxy's credentials.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum TelegramHttpError {
    #[error("Telegram proxy_url is invalid")]
    Proxy,
    #[error("Telegram HTTP client could not be built")]
    Client,
    /// Any answer outside 2xx, a redirect included.
    #[error("Telegram {method} failed with HTTP {status}: {description}")]
    Status {
        method: String,
        status: u16,
        /// Telegram's own reason on one line, cut to a fixed length; empty when it gave none.
        description: String,
        /// The wait Telegram asked for, uncut when it came in the JSON body.
        retry_after: Option<Duration>,
    },
    /// No connection was made, so Telegram did not receive the request.
    #[error("Telegram could not be reached")]
    Unsent,
    /// The connection was reset. Telegram may have acted on the request.
    #[error("the connection to Telegram was reset before it answered")]
    ReadFailed,
    #[error("the Telegram request timed out")]
    TimedOut,
    #[error("the Telegram request failed before a complete answer")]
    Failed,
    #[error("Telegram {0} returned a response that is not JSON")]
    NotJson(String),
    #[error("Telegram {0} returned a non-object response")]
    NotAnObject(String),
}

impl From<reqwest::Error> for TelegramHttpError {
    /// Keeps the kind only: the error's text can hold the URL, and the URL holds the token.
    fn from(error: reqwest::Error) -> Self {
        if error.is_connect() {
            return Self::Unsent;
        }
        if error.is_timeout() {
            return Self::TimedOut;
        }
        let mut source = error.source();
        while let Some(cause) = source {
            if let Some(failure) = cause.downcast_ref::<io::Error>()
                && matches!(
                    failure.kind(),
                    io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted
                )
            {
                return Self::ReadFailed;
            }
            source = cause.source();
        }
        Self::Failed
    }
}

/// A client for one bot. It has no `Debug`, so the token cannot reach a log through it.
pub struct TelegramHttp {
    client: Client,
    /// The API root every call and every file download goes to.
    root: String,
    base: String,
    token: String,
}

impl TelegramHttp {
    /// `proxy_url` is an address [`crate::telegram_proxy::resolve_telegram_proxy_url`]
    /// accepted. Without one, the proxy variables in the environment apply, as in Python.
    pub fn new(
        api_root: &str,
        token: &str,
        proxy_url: Option<&str>,
    ) -> Result<Self, TelegramHttpError> {
        // No total timeout: each call bounds its own silences (see [`Self::answer`]).
        let mut builder = Client::builder()
            .connect_timeout(REQUEST_TIMEOUT)
            .redirect(Policy::none());
        if let Some(address) = proxy_url {
            let proxy = Proxy::all(proxy_target(address)?).map_err(|_| TelegramHttpError::Proxy)?;
            builder = builder.proxy(proxy);
        }
        Ok(Self {
            client: builder.build().map_err(|_| TelegramHttpError::Client)?,
            root: api_root.to_owned(),
            base: format!("{api_root}/bot{token}"),
            token: token.to_owned(),
        })
    }

    /// Calls `method` once within `timeout` in all, which is also the limit on each silence:
    /// a long poll's answer is silent until Telegram has an update or its own wait ends, so
    /// [`REQUEST_TIMEOUT`] cannot bound it. The long poll passes 35 s, Python's `getUpdates`
    /// `timeout=35.0`, for both.
    pub async fn call_within(
        &self,
        method: &str,
        payload: Option<&Value>,
        timeout: Duration,
    ) -> Result<Map<String, Value>, TelegramHttpError> {
        let mut request = self
            .client
            .post(format!("{}/{method}", self.base))
            .timeout(timeout);
        if let Some(payload) = payload {
            request = request.json(payload);
        }
        self.answer(method, request, timeout).await
    }

    /// Calls `method` once with a `multipart/form-data` body; each silence while sending or
    /// reading gets [`REQUEST_TIMEOUT`], and the call has no total limit.
    pub async fn call_form_once(
        &self,
        method: &str,
        form: Form,
    ) -> Result<Map<String, Value>, TelegramHttpError> {
        let request = self
            .client
            .post(format!("{}/{method}", self.base))
            .multipart(form);
        self.answer(method, request, REQUEST_TIMEOUT).await
    }

    /// The download URL of the bot's file at `file_path`, on the client's own API root.
    /// `None` unless the parsed URL keeps the root's origin, has no query or fragment and its
    /// path is exactly `<root path>/file/bot<token>/<file_path>`, so no path (percent-encoded
    /// or not) can move the download elsewhere. The URL holds the token: never show or log it.
    pub(crate) fn file_url(&self, file_path: &str) -> Option<Url> {
        let root = Url::parse(&self.root).ok()?;
        let url = Url::parse(&format!(
            "{}/file/bot{}/{file_path}",
            self.root.trim_end_matches('/'),
            self.token
        ))
        .ok()?;
        let expected = format!(
            "{}/file/bot{}/{file_path}",
            root.path().trim_end_matches('/'),
            self.token
        );
        let exact = url.origin() == root.origin()
            && url.path() == expected
            && url.query().is_none()
            && url.fragment().is_none();
        exact.then_some(url)
    }

    /// Starts one download of `url` (from [`Self::file_url`]) and returns it with its body
    /// unread once the status is 2xx. Any other answer fails as a
    /// [`TelegramHttpError::Status`] of `file download`, its reason cleaned of the token; no
    /// error carries the URL. Each silence gets [`REQUEST_TIMEOUT`]; the download has no
    /// total limit.
    pub(crate) async fn download_once(&self, url: &Url) -> Result<Download, TelegramHttpError> {
        let response = send(self.client.get(url.clone()), REQUEST_TIMEOUT).await?;
        if response.status().is_success() {
            return Ok(Download { response });
        }
        // A non-2xx answer always reads as an error.
        Err(self
            .read_answer("file download", response, REQUEST_TIMEOUT)
            .await
            .err()
            .unwrap_or(TelegramHttpError::Failed))
    }

    /// Sends `request` and reads its answer, allowing `idle` for each silence.
    async fn answer(
        &self,
        method: &str,
        request: RequestBuilder,
        idle: Duration,
    ) -> Result<Map<String, Value>, TelegramHttpError> {
        let response = send(request, idle).await?;
        self.read_answer(method, response, idle).await
    }

    /// Reads an answer of at most [`MAX_ANSWER_BYTES`], allowing `idle` for each part.
    async fn read_answer(
        &self,
        method: &str,
        mut response: Response,
        idle: Duration,
    ) -> Result<Map<String, Value>, TelegramHttpError> {
        let status = response.status().as_u16();
        let retry_after = response
            .headers()
            .get(RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let mut body = Vec::new();
        while let Some(part) = next_chunk(&mut response, idle).await? {
            if body.len() + part.len() > MAX_ANSWER_BYTES {
                return Err(TelegramHttpError::Failed);
            }
            body.extend_from_slice(&part);
        }
        read_reply(method, &self.token, status, retry_after.as_deref(), &body)
    }

    /// Calls `method` once; each silence while sending or reading gets [`REQUEST_TIMEOUT`],
    /// and the call has no total limit.
    pub async fn call_once(
        &self,
        method: &str,
        payload: Option<&Value>,
    ) -> Result<Map<String, Value>, TelegramHttpError> {
        let mut request = self.client.post(format!("{}/{method}", self.base));
        if let Some(payload) = payload {
            request = request.json(payload);
        }
        self.answer(method, request, REQUEST_TIMEOUT).await
    }

    /// Telegram's reason from an answer, cleaned as every error's description is.
    pub(crate) fn clean_description(&self, text: &str) -> String {
        safe_description(text, &self.token)
    }

    /// Calls `method` with [`with_retries`].
    pub async fn post_json(
        &self,
        method: &str,
        payload: &Value,
        message_id: Option<&str>,
        on_rate_limit: &(dyn Fn(Duration) + Send + Sync),
    ) -> Result<Map<String, Value>, TelegramHttpError> {
        with_retries(message_id, on_rate_limit, || {
            self.call_once(method, Some(payload))
        })
        .await
    }
}

/// A started download, its body read one part at a time, each within [`REQUEST_TIMEOUT`].
pub(crate) struct Download {
    response: Response,
}

impl Download {
    /// The length the answer states, if any.
    pub(crate) fn content_length(&self) -> Option<u64> {
        self.response.content_length()
    }

    /// The next part of the file, or `None` once it is whole.
    pub(crate) async fn chunk(&mut self) -> Result<Option<Chunk>, TelegramHttpError> {
        next_chunk(&mut self.response, REQUEST_TIMEOUT).await
    }
}

/// The next part of `response`'s body, failing as timed out after `idle` without one.
async fn next_chunk(
    response: &mut Response,
    idle: Duration,
) -> Result<Option<Chunk>, TelegramHttpError> {
    match tokio::time::timeout(idle, response.chunk()).await {
        Ok(part) => Ok(part?),
        Err(_) => Err(TelegramHttpError::TimedOut),
    }
}

/// When a request last made progress, on the tokio clock.
type Progress = Arc<Mutex<Instant>>;

fn mark(progress: &Progress) {
    *progress.lock().unwrap_or_else(PoisonError::into_inner) = Instant::now();
}

fn last(progress: &Progress) -> Instant {
    *progress.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Sends `request` and waits for the answer's head, failing as timed out once `idle` passes
/// with no progress: each part of the body the connection takes is progress, and once the
/// body is all taken the head gets `idle` of its own. A total limit set on the request
/// still applies.
async fn send(request: RequestBuilder, idle: Duration) -> Result<Response, TelegramHttpError> {
    let (client, request) = request.build_split();
    let mut request = request?;
    let progress: Progress = Arc::new(Mutex::new(Instant::now()));
    if let Some(inner) = request.body_mut().take() {
        *request.body_mut() = Some(reqwest::Body::wrap(Marked {
            inner,
            rest: None,
            progress: Arc::clone(&progress),
        }));
    }
    let mut sending = pin!(client.execute(request));
    loop {
        let since = last(&progress);
        let mut quiet = pin!(tokio::time::sleep_until(since + idle));
        // The limit is checked first, as reqwest checks its own timeouts before the request:
        // a connection still pending when it passes fails as timed out, not as unsent.
        let sent = std::future::poll_fn(|cx| {
            if quiet.as_mut().poll(cx).is_ready() {
                return Poll::Ready(None);
            }
            sending.as_mut().poll(cx).map(Some)
        })
        .await;
        match sent {
            Some(response) => return Ok(response?),
            None if last(&progress) == since => return Err(TelegramHttpError::TimedOut),
            None => {}
        }
    }
}

/// A request body handed on in pieces of at most [`SEND_PIECE_BYTES`], marking progress as
/// the connection takes each one.
struct Marked {
    inner: reqwest::Body,
    /// What is left of the part being handed on.
    rest: Option<Chunk>,
    progress: Progress,
}

impl HttpBody for Marked {
    type Data = Chunk;
    type Error = reqwest::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Chunk>, reqwest::Error>>> {
        let this = &mut *self;
        let mut rest = match this.rest.take() {
            Some(rest) => rest,
            None => {
                let polled = ready!(Pin::new(&mut this.inner).poll_frame(cx));
                mark(&this.progress);
                match polled {
                    Some(Ok(frame)) => match frame.into_data() {
                        Ok(data) => data,
                        Err(frame) => return Poll::Ready(Some(Ok(frame))),
                    },
                    other => return Poll::Ready(other),
                }
            }
        };
        mark(&this.progress);
        if rest.len() > SEND_PIECE_BYTES {
            let piece = rest.split_to(SEND_PIECE_BYTES);
            this.rest = Some(rest);
            return Poll::Ready(Some(Ok(Frame::data(piece))));
        }
        Poll::Ready(Some(Ok(Frame::data(rest))))
    }

    fn is_end_stream(&self) -> bool {
        self.rest.is_none() && self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        let rest = self
            .rest
            .as_ref()
            .map_or(0, |rest| u64::try_from(rest.len()).unwrap_or(u64::MAX));
        let inner = self.inner.size_hint();
        let mut hint = SizeHint::new();
        hint.set_lower(inner.lower().saturating_add(rest));
        if let Some(upper) = inner.upper() {
            hint.set_upper(upper.saturating_add(rest));
        }
        hint
    }
}

/// The proxy address as the client needs it to connect the way Python does: both SOCKS
/// schemes leave the host lookup to the proxy, and a missing SOCKS port is 1080.
pub fn proxy_target(address: &str) -> Result<Url, TelegramHttpError> {
    let mut url = Url::parse(address).map_err(|_| TelegramHttpError::Proxy)?;
    if url.scheme() != "http" {
        url.set_scheme("socks5h")
            .map_err(|()| TelegramHttpError::Proxy)?;
        if url.port().is_none() {
            url.set_port(Some(1080))
                .map_err(|()| TelegramHttpError::Proxy)?;
        }
    }
    Ok(url)
}

/// Runs `attempt` up to four times. Rate limits, server errors and requests that were never
/// sent are retried. A reset connection is retried only for an outbound message, which names
/// its `message_id`: sending it twice is better than losing it. `on_rate_limit` hears the
/// wait of every rate limit.
pub async fn with_retries<T, F>(
    message_id: Option<&str>,
    on_rate_limit: &(dyn Fn(Duration) + Send + Sync),
    mut attempt: impl FnMut() -> F,
) -> Result<T, TelegramHttpError>
where
    F: Future<Output = Result<T, TelegramHttpError>>,
{
    let mut tries = 0;
    loop {
        let error = match attempt().await {
            Ok(value) => return Ok(value),
            Err(error) => error,
        };
        let backoff = Duration::from_secs(1 << tries);
        let wait = match &error {
            TelegramHttpError::Status {
                status: 429,
                retry_after,
                ..
            } => {
                let wait = retry_after.unwrap_or(backoff);
                on_rate_limit(wait);
                (wait <= MAX_RETRY_WAIT).then_some(wait)
            }
            TelegramHttpError::Status { status, .. } if *status >= 500 => Some(backoff),
            TelegramHttpError::Unsent => Some(backoff),
            TelegramHttpError::ReadFailed if message_id.is_some() => Some(backoff),
            _ => None,
        };
        let Some(wait) = wait.filter(|_| tries < MAX_RETRIES) else {
            return Err(error);
        };
        tries += 1;
        tracing::warn!(
            message_id = message_id.unwrap_or("unavailable"),
            %error,
            wait_seconds = wait.as_secs_f64(),
            attempt = tries,
            attempts = MAX_RETRIES + 1,
            "retrying a Telegram request"
        );
        tokio::time::sleep(wait).await;
    }
}

/// The JSON object in a 2xx answer, or the error any other answer stands for.
pub fn read_reply(
    method: &str,
    token: &str,
    status: u16,
    retry_after: Option<&str>,
    body: &[u8],
) -> Result<Map<String, Value>, TelegramHttpError> {
    let parsed = serde_json::from_slice::<Value>(body);
    if (200..300).contains(&status) {
        return match parsed {
            Ok(Value::Object(answer)) => Ok(answer),
            Ok(_) => Err(TelegramHttpError::NotAnObject(method.to_owned())),
            Err(_) => Err(TelegramHttpError::NotJson(method.to_owned())),
        };
    }
    let answer = parsed.unwrap_or_default();
    let description = answer["description"].as_str().unwrap_or_default();
    Err(TelegramHttpError::Status {
        method: method.to_owned(),
        status,
        description: safe_description(description, token),
        retry_after: answer["parameters"]["retry_after"]
            .as_u64()
            .map(Duration::from_secs)
            .or_else(|| header_wait(retry_after?)),
    })
}

/// Telegram's reason without control or format characters (bidi overrides and zero-width
/// characters among them), line or paragraph separators, or the token. The cut comes last, so it never
/// leaves part of a token behind.
pub(crate) fn safe_description(text: &str, token: &str) -> String {
    let mut text = text.replace(
        |ch: char| {
            matches!(
                ch.general_category(),
                GeneralCategory::Control
                    | GeneralCategory::Format
                    | GeneralCategory::LineSeparator
                    | GeneralCategory::ParagraphSeparator
            )
        },
        " ",
    );
    if !token.is_empty() {
        text = text.replace(token, "***");
    }
    text.chars().take(MAX_DESCRIPTION_CHARS).collect()
}

/// The wait in a `Retry-After` header, in seconds or as a date, cut to [`MAX_RETRY_WAIT`].
fn header_wait(value: &str) -> Option<Duration> {
    let value = value.trim();
    let seconds = value.parse::<f64>().ok().or_else(|| {
        let until = DateTime::parse_from_rfc2822(value).ok()?;
        Some((until.to_utc() - Utc::now()).as_seconds_f64())
    })?;
    if !seconds.is_finite() {
        return Some(MAX_RETRY_WAIT);
    }
    Some(Duration::from_secs_f64(
        seconds.clamp(0.0, MAX_RETRY_WAIT.as_secs_f64()),
    ))
}

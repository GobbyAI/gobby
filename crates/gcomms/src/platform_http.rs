//! Calls a chat platform's HTTP API for the adapters: one credential that goes to the
//! platform's own root only, bounded time and size, and Python's retry rules
//! (`_retry_request` in `src/gobby/communications/adapters/base.py:269-369`). The transport
//! under it (silence limits, the answer cap, how a failure is told apart) also serves
//! [`crate::telegram_http`].
//!
//! An error names the platform and what went wrong. It carries no URL, header or body, so it
//! holds no credential.

use std::error::Error;
use std::fmt;
use std::io;
use std::net::IpAddr;
use std::pin::{Pin, pin};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll, ready};
use std::time::Duration;

use chrono::{DateTime, NaiveDateTime, Utc};
use http_body::{Body as HttpBody, Frame, SizeHint};
use reqwest::header::{AUTHORIZATION, HOST, HeaderMap, HeaderValue, RETRY_AFTER};
use reqwest::redirect::Policy;
use reqwest::{Client, Method, Request, RequestBuilder, Response, Url};
use serde_json::Value;
use tokio::time::Instant;
use unicode_properties::{GeneralCategory, UnicodeGeneralCategory};

use crate::adapter::AdapterError;

/// The longest wait a retry sits out; a longer `Retry-After` is cut to it.
pub const MAX_RETRY_WAIT: Duration = Duration::from_secs(120);

/// Retries after the first attempt: four attempts in all, as in Python.
const MAX_RETRIES: u32 = 3;

/// The longest answer that is read; Python reads any length.
pub(crate) const MAX_ANSWER_BYTES: usize = 8 * 1024 * 1024;

/// The most characters of platform text an error or a log keeps.
const MAX_TEXT_CHARS: usize = 500;

/// The most bytes of a request body handed on at once, so sending marks progress as the
/// connection takes the body rather than once for a whole file.
const SEND_PIECE_BYTES: usize = 64 * 1024;

/// How much sooner than the silence limit a new connection gives up. A connection that
/// hangs then fails as unsent, as Python's `ConnectTimeout` does, and is retried.
const CONNECT_MARGIN: Duration = Duration::from_secs(1);

/// A piece of a request or response body.
pub(crate) type Chunk = <reqwest::Body as HttpBody>::Data;

/// How a platform call failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Failure {
    #[error("HTTP client could not be built")]
    Client,
    /// A path that is not a relative path under the API root.
    #[error("request path leaves the API root")]
    Path,
    /// Any answer outside 2xx, a redirect included.
    #[error("request failed with HTTP {status}")]
    Status {
        status: u16,
        /// The wait `Retry-After` asked for, cut to two minutes.
        retry_after: Option<Duration>,
    },
    /// No connection was made, so the platform did not receive the request.
    #[error("could not be reached")]
    Unsent,
    /// The connection was reset. The platform may have acted on the request.
    #[error("reset the connection before it answered")]
    ReadFailed,
    #[error("request timed out")]
    TimedOut,
    #[error("request failed before a complete answer")]
    Failed,
    #[error("returned a response that is not JSON")]
    NotJson,
}

/// A failed call to `platform`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{platform} {failure}")]
pub struct PlatformHttpError {
    pub platform: &'static str,
    pub failure: Failure,
}

impl From<PlatformHttpError> for AdapterError {
    /// Transient as Python's `_transient_init_failure` counts it: unreachable, 429 and 5xx.
    fn from(error: PlatformHttpError) -> Self {
        let text = error.to_string();
        match error.failure {
            Failure::Client => Self::Config(text),
            Failure::Unsent | Failure::ReadFailed | Failure::TimedOut | Failure::Failed => {
                Self::Transient(text)
            }
            Failure::Status { status, .. } if status == 429 || status >= 500 => {
                Self::Transient(text)
            }
            Failure::Status { .. } | Failure::Path | Failure::NotJson => Self::Platform(text),
        }
    }
}

/// A platform's answer. Its `Debug` shows the status alone: a body can hold a token.
pub struct Answer {
    pub status: u16,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
}

impl fmt::Debug for Answer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Answer")
            .field("status", &self.status)
            .finish_non_exhaustive()
    }
}

impl Answer {
    /// The answer when its status is 2xx (Python's `raise_for_status`).
    pub fn accepted(self, platform: &'static str) -> Result<Self, PlatformHttpError> {
        if (200..300).contains(&self.status) {
            return Ok(self);
        }
        let retry_after = self
            .headers
            .get(RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .and_then(header_wait);
        Err(PlatformHttpError {
            platform,
            failure: Failure::Status {
                status: self.status,
                retry_after,
            },
        })
    }

    pub fn json(&self, platform: &'static str) -> Result<Value, PlatformHttpError> {
        serde_json::from_slice(&self.body).map_err(|_| PlatformHttpError {
            platform,
            failure: Failure::NotJson,
        })
    }
}

/// One platform API root and the credential for it. It has no `Debug`, so the credential
/// cannot reach a log through it.
pub struct PlatformHttp {
    platform: &'static str,
    client: Client,
    root: Url,
    idle: Duration,
}

impl PlatformHttp {
    /// `authorization` is the whole `Authorization` header value. `idle` bounds each silence
    /// of a call, as httpx's timeout does; a call that keeps moving has no total limit. The
    /// root is an http or https URL without user info or fragment. Only a client without a
    /// credential may have a query in its root, for an address a platform handed out, such as
    /// an upload URL; such a client calls its root alone.
    pub fn new(
        platform: &'static str,
        root: &str,
        authorization: Option<&str>,
        idle: Duration,
    ) -> Result<Self, PlatformHttpError> {
        let refuse = || PlatformHttpError {
            platform,
            failure: Failure::Client,
        };
        let root = Url::parse(root).map_err(|_| refuse())?;
        let usable = matches!(root.scheme(), "http" | "https")
            && root.has_host()
            && root.username().is_empty()
            && root.password().is_none()
            && root.fragment().is_none()
            && (root.query().is_none() || authorization.is_none());
        if !usable {
            return Err(refuse());
        }
        let mut headers = HeaderMap::new();
        if let Some(value) = authorization {
            let mut value = HeaderValue::from_str(value).map_err(|_| refuse())?;
            value.set_sensitive(true);
            headers.insert(AUTHORIZATION, value);
        }
        // No total timeout: each call bounds its own silences (see [`execute`]).
        let mut client = Client::builder()
            .connect_timeout(idle.saturating_sub(CONNECT_MARGIN))
            .redirect(Policy::none())
            .default_headers(headers);
        // The environment's proxy must not see a call to this machine.
        let ip = root.host_str().and_then(|host| {
            let host = host.trim_start_matches('[').trim_end_matches(']');
            host.parse::<IpAddr>().ok()
        });
        if ip.is_some_and(|ip| ip.is_loopback()) {
            client = client.no_proxy();
        }
        let client = client.build().map_err(|_| refuse())?;
        Ok(Self {
            platform,
            client,
            root,
            idle,
        })
    }

    fn failed(&self, failure: Failure) -> PlatformHttpError {
        PlatformHttpError {
            platform: self.platform,
            failure,
        }
    }

    /// `path` under the root. Python joins a path with or without its leading slash; an empty
    /// path is the root itself. A path that names another host (`//host`, `scheme:`) is
    /// refused, and so is one whose dot segments climb out of the root, in any spelling.
    fn url(&self, path: &str) -> Result<Url, PlatformHttpError> {
        if path.is_empty() {
            return Ok(self.root.clone());
        }
        let rest = path.strip_prefix('/').unwrap_or(path);
        let first = rest.split('/').next().unwrap_or_default();
        if self.root.query().is_some() || rest.starts_with('/') || first.contains(':') {
            return Err(self.failed(Failure::Path));
        }
        let base = self.root.as_str().trim_end_matches('/');
        let url = Url::parse(&format!("{base}/{rest}")).map_err(|_| self.failed(Failure::Path))?;
        if self.within_root(&url) {
            Ok(url)
        } else {
            Err(self.failed(Failure::Path))
        }
    }

    /// Whether `url`, as parsed and normalized, is the root or lies under its path on the
    /// root's own origin. The credential goes to no other address.
    fn within_root(&self, url: &Url) -> bool {
        let root_path = self.root.path().trim_end_matches('/');
        let under = url.path() == self.root.path()
            || url
                .path()
                .strip_prefix(root_path)
                .is_some_and(|tail| tail.starts_with('/'));
        url.origin() == self.root.origin()
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none()
            && under
    }

    /// Calls `path` under the root once. `shape` adds the payload, query parameters and
    /// headers. Once the request is built it must still go to the address `path` named:
    /// shaping may add query parameters only when the root has no query, and may not set
    /// `Host`. The request is always sent by this client, with its redirect policy.
    pub async fn send_once(
        &self,
        method: Method,
        path: &str,
        shape: impl FnOnce(RequestBuilder) -> RequestBuilder,
    ) -> Result<Answer, PlatformHttpError> {
        let url = self.url(path)?;
        let request = shape(self.client.request(method, url.clone()))
            .build()
            .map_err(|error| self.failed(classify(&error)))?;
        let mut sent = request.url().clone();
        let mut want = url;
        if self.root.query().is_none() {
            sent.set_query(None);
            want.set_query(None);
        }
        if sent != want || request.headers().contains_key(HOST) {
            return Err(self.failed(Failure::Path));
        }
        let mut response = execute(&self.client, request, self.idle)
            .await
            .map_err(|failure| self.failed(failure))?;
        let status = response.status().as_u16();
        let headers = std::mem::take(response.headers_mut());
        let body = read_body(&mut response, self.idle)
            .await
            .map_err(|failure| self.failed(failure))?;
        Answer {
            status,
            headers,
            body,
        }
        .accepted(self.platform)
    }

    /// Calls `path` with [`with_retries`]. `shape` builds the payload of every attempt.
    pub async fn send(
        &self,
        method: Method,
        path: &str,
        on_rate_limit: &(dyn Fn(Duration) + Send + Sync),
        shape: impl Fn(RequestBuilder) -> RequestBuilder,
    ) -> Result<Answer, PlatformHttpError> {
        with_retries(on_rate_limit, || {
            self.send_once(method.clone(), path, &shape)
        })
        .await
    }
}

/// Runs `attempt` up to four times, as Python's `_retry_request` does: after a 429, a 5xx or
/// a request that was never sent. A request that may have arrived is not sent again.
/// `on_rate_limit` hears the wait of every 429, the last one included.
pub async fn with_retries<T, F>(
    on_rate_limit: &(dyn Fn(Duration) + Send + Sync),
    mut attempt: impl FnMut() -> F,
) -> Result<T, PlatformHttpError>
where
    F: Future<Output = Result<T, PlatformHttpError>>,
{
    let mut tries = 0;
    loop {
        let error = match attempt().await {
            Ok(value) => return Ok(value),
            Err(error) => error,
        };
        let backoff = Duration::from_secs(1 << tries);
        let wait = match error.failure {
            Failure::Status {
                status: 429,
                retry_after,
            } => {
                let wait = retry_after.unwrap_or(backoff);
                on_rate_limit(wait);
                Some(wait)
            }
            Failure::Status { status, .. } if status >= 500 => Some(backoff),
            Failure::Unsent => Some(backoff),
            _ => None,
        };
        let Some(wait) = wait.filter(|_| tries < MAX_RETRIES) else {
            return Err(error);
        };
        tries += 1;
        tracing::warn!(
            %error,
            wait_seconds = wait.as_secs_f64(),
            attempt = tries,
            attempts = MAX_RETRIES + 1,
            "retrying a platform request"
        );
        tokio::time::sleep(wait).await;
    }
}

/// Text from a platform, made fit for an error or a log: one line without control or format
/// characters (bidi overrides and zero-width characters among them), without `secrets`, cut
/// to 500 characters. The cut comes last, so it never leaves part of a secret behind.
pub fn clean_text(text: &str, secrets: &[&str]) -> String {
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
    for secret in secrets.iter().filter(|secret| !secret.is_empty()) {
        text = text.replace(secret, "***");
    }
    text.chars().take(MAX_TEXT_CHARS).collect()
}

/// The kind of a transport failure only: the error's text can hold the URL, and a URL can
/// hold a token.
pub(crate) fn classify(error: &reqwest::Error) -> Failure {
    if error.is_connect() {
        return Failure::Unsent;
    }
    if error.is_timeout() {
        return Failure::TimedOut;
    }
    let mut source = error.source();
    while let Some(cause) = source {
        if let Some(failure) = cause.downcast_ref::<io::Error>()
            && matches!(
                failure.kind(),
                io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted
            )
        {
            return Failure::ReadFailed;
        }
        source = cause.source();
    }
    Failure::Failed
}

/// The wait in a `Retry-After` header, in seconds or as a date in any form [`header_date`]
/// reads, cut to [`MAX_RETRY_WAIT`].
pub(crate) fn header_wait(value: &str) -> Option<Duration> {
    wait_until(value, header_date)
}

/// As [`header_wait`], with only RFC 2822 dates carrying a zone, as Telegram has always read
/// them.
pub(crate) fn rfc2822_header_wait(value: &str) -> Option<Duration> {
    wait_until(value, |value| {
        Some(DateTime::parse_from_rfc2822(value).ok()?.to_utc())
    })
}

fn wait_until(value: &str, date: impl Fn(&str) -> Option<DateTime<Utc>>) -> Option<Duration> {
    let value = value.trim();
    let seconds = value
        .parse::<f64>()
        .ok()
        .or_else(|| Some((date(value)? - Utc::now()).as_seconds_f64()))?;
    if !seconds.is_finite() {
        return Some(MAX_RETRY_WAIT);
    }
    Some(Duration::from_secs_f64(
        seconds.clamp(0.0, MAX_RETRY_WAIT.as_secs_f64()),
    ))
}

/// A `Retry-After` date in the three HTTP forms Python's `parsedate_to_datetime` reads: RFC
/// 2822 (with or without a zone; none means UTC, as Python assumes), RFC 850 and asctime.
fn header_date(value: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc2822(value)
        .or_else(|_| DateTime::parse_from_rfc2822(&format!("{value} +0000")))
        .map(|date| date.to_utc())
        .ok()
        .or_else(|| {
            ["%A, %d-%b-%y %H:%M:%S GMT", "%a %b %e %H:%M:%S %Y"]
                .iter()
                .find_map(|form| NaiveDateTime::parse_from_str(value, form).ok())
                .map(|date| date.and_utc())
        })
}

/// Reads an answer of at most [`MAX_ANSWER_BYTES`], allowing `idle` for each part.
pub(crate) async fn read_body(response: &mut Response, idle: Duration) -> Result<Vec<u8>, Failure> {
    let mut body = Vec::new();
    while let Some(part) = next_chunk(response, idle).await? {
        if body.len() + part.len() > MAX_ANSWER_BYTES {
            return Err(Failure::Failed);
        }
        body.extend_from_slice(&part);
    }
    Ok(body)
}

/// The next part of `response`'s body, failing as timed out after `idle` without one.
pub(crate) async fn next_chunk(
    response: &mut Response,
    idle: Duration,
) -> Result<Option<Chunk>, Failure> {
    match tokio::time::timeout(idle, response.chunk()).await {
        Ok(part) => part.map_err(|error| classify(&error)),
        Err(_) => Err(Failure::TimedOut),
    }
}

/// Builds `request` and sends it; see [`execute`].
pub(crate) async fn send(request: RequestBuilder, idle: Duration) -> Result<Response, Failure> {
    let (client, request) = request.build_split();
    let request = request.map_err(|error| classify(&error))?;
    execute(&client, request, idle).await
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
pub(crate) async fn execute(
    client: &Client,
    mut request: Request,
    idle: Duration,
) -> Result<Response, Failure> {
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
            Some(response) => return response.map_err(|error| classify(&error)),
            None if last(&progress) == since => return Err(Failure::TimedOut),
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

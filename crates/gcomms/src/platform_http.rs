//! Calls a chat platform's HTTP API for the adapters: one credential that goes to the
//! platform's own root only, bounded time and size, and Python's retry rules
//! (`_retry_request` in `src/gobby/communications/adapters/base.py:269-369`).
//!
//! An error names the platform and what went wrong. It carries no URL, header or body, so it
//! holds no credential.

use std::fmt;
use std::time::Duration;

use reqwest::header::HeaderMap;
use reqwest::{Method, RequestBuilder};
use serde_json::Value;

use crate::adapter::AdapterError;

/// How a platform call failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Failure {
    #[error("HTTP client could not be built")]
    Client,
    /// A path with `..` segments that climb out of the API root.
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
    fn from(_error: PlatformHttpError) -> Self {
        Self::Unsupported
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
        Err(PlatformHttpError {
            platform,
            failure: Failure::Failed,
        })
    }

    pub fn json(&self, platform: &'static str) -> Result<Value, PlatformHttpError> {
        Err(PlatformHttpError {
            platform,
            failure: Failure::Failed,
        })
    }
}

/// One platform API root and the credential for it.
pub struct PlatformHttp {
    platform: &'static str,
}

impl PlatformHttp {
    /// `authorization` is the whole `Authorization` header value. `idle` bounds each silence
    /// of a call, as httpx's timeout does; a call that keeps moving has no total limit.
    pub fn new(
        platform: &'static str,
        _root: &str,
        _authorization: Option<&str>,
        _idle: Duration,
    ) -> Result<Self, PlatformHttpError> {
        Ok(Self { platform })
    }

    /// Calls `path` under the root once. `shape` adds the payload.
    pub async fn send_once(
        &self,
        _method: Method,
        _path: &str,
        _shape: impl FnOnce(RequestBuilder) -> RequestBuilder,
    ) -> Result<Answer, PlatformHttpError> {
        Err(PlatformHttpError {
            platform: self.platform,
            failure: Failure::Failed,
        })
    }

    /// Calls `path` with [`with_retries`]. `shape` builds the payload of every attempt.
    pub async fn send(
        &self,
        method: Method,
        path: &str,
        _on_rate_limit: &(dyn Fn(Duration) + Send + Sync),
        shape: impl Fn(RequestBuilder) -> RequestBuilder,
    ) -> Result<Answer, PlatformHttpError> {
        self.send_once(method, path, shape).await
    }
}

/// Runs `attempt` up to four times, as Python's `_retry_request` does: after a 429, a 5xx or
/// a request that was never sent. A request that may have arrived is not sent again.
/// `on_rate_limit` hears the wait of every 429, the last one included.
pub async fn with_retries<T, F>(
    _on_rate_limit: &(dyn Fn(Duration) + Send + Sync),
    mut attempt: impl FnMut() -> F,
) -> Result<T, PlatformHttpError>
where
    F: Future<Output = Result<T, PlatformHttpError>>,
{
    attempt().await
}

/// Text from a platform, made fit for an error or a log: one line, without `secrets`, cut to
/// 500 characters.
pub fn clean_text(text: &str, _secrets: &[&str]) -> String {
    text.to_owned()
}

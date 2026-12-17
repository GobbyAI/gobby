//! Calls to the Telegram Bot API: the client, its retries and its errors (Python's
//! `TelegramAdapter._post_json` and `BaseChannelAdapter._retry_request` in
//! `src/gobby/communications/adapters/`). Nothing calls it yet, and the calls themselves are
//! not written: no client can be built and nothing is retried.

use std::time::Duration;

use reqwest::Url;
use serde_json::{Map, Value};

/// The only API root a channel may use; tests pass a loopback one.
pub const TELEGRAM_API_ROOT: &str = "https://api.telegram.org";

/// The limit on one whole request. Python gives each phase (connect, write, read) as long.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// The longest wait a retry sits out. A longer one goes back to the caller.
pub const MAX_RETRY_WAIT: Duration = Duration::from_secs(120);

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
        /// Telegram's own reason, or empty when it gave none.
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

/// A client for one bot. It has no `Debug`, so the token cannot reach a log through it.
pub struct TelegramHttp {}

impl TelegramHttp {
    /// `proxy_url` is an address [`crate::telegram_proxy::resolve_telegram_proxy_url`]
    /// accepted. Without one, the proxy variables in the environment apply, as in Python.
    pub fn new(
        _api_root: &str,
        _token: &str,
        _proxy_url: Option<&str>,
    ) -> Result<Self, TelegramHttpError> {
        Err(TelegramHttpError::Client)
    }

    /// Calls `method` once.
    pub async fn call_once(
        &self,
        _method: &str,
        _payload: Option<&Value>,
    ) -> Result<Map<String, Value>, TelegramHttpError> {
        Err(TelegramHttpError::Failed)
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

/// The proxy address as the client needs it to connect the way Python does: both SOCKS
/// schemes leave the host lookup to the proxy, and a missing SOCKS port is 1080.
pub fn proxy_target(_address: &str) -> Result<Url, TelegramHttpError> {
    Err(TelegramHttpError::Proxy)
}

/// Runs `attempt` up to four times. Rate limits, server errors and requests that were never
/// sent are retried. A reset connection is retried only for an outbound message, which names
/// its `message_id`: sending it twice is better than losing it. `on_rate_limit` hears the
/// wait of every rate limit.
pub async fn with_retries<T, F>(
    _message_id: Option<&str>,
    _on_rate_limit: &(dyn Fn(Duration) + Send + Sync),
    mut attempt: impl FnMut() -> F,
) -> Result<T, TelegramHttpError>
where
    F: Future<Output = Result<T, TelegramHttpError>>,
{
    attempt().await
}

/// The JSON object in a 2xx answer, or the error any other answer stands for.
pub fn read_reply(
    _method: &str,
    _token: &str,
    _status: u16,
    _retry_after: Option<&str>,
    _body: &[u8],
) -> Result<Map<String, Value>, TelegramHttpError> {
    Err(TelegramHttpError::Failed)
}

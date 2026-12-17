//! The optional proxy for Telegram calls (`src/gobby/communications/telegram_proxy.py`). The
//! rules are not written yet: every address is refused.

use serde_json::Value;

use crate::adapter::SecretLookup;

/// Why a channel's `proxy_url` is refused. No message repeats the address, which may hold
/// credentials.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ProxyUrlError {
    #[error("Telegram proxy_url must be a string")]
    NotText,
    #[error("Telegram proxy_url $secret: reference must name a secret")]
    UnnamedSecret,
    #[error("Could not resolve Telegram proxy_url")]
    UnresolvedSecret,
    #[error("Telegram proxy_url is invalid")]
    Invalid,
    #[error("Telegram proxy_url must use http, socks5, or socks5h")]
    Scheme,
    #[error("Telegram proxy_url must include a host")]
    MissingHost,
    #[error("Telegram proxy_url credentials must use a $secret: reference")]
    PlainCredentials,
}

/// The proxy address a channel's `proxy_url` setting names, with a `$secret:` reference
/// resolved; `None` for a direct connection. Credentials are allowed only in a secret.
pub fn resolve_telegram_proxy_url(
    _value: Option<&Value>,
    _secrets: &dyn SecretLookup,
) -> Result<Option<String>, ProxyUrlError> {
    Err(ProxyUrlError::Invalid)
}

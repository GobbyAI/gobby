//! The optional proxy for Telegram calls (`src/gobby/communications/telegram_proxy.py`).

use serde_json::Value;

use crate::adapter::SecretLookup;
use crate::telegram_formatting::{py_isspace, py_strip, urlsplit};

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
    value: Option<&Value>,
    secrets: &dyn SecretLookup,
) -> Result<Option<String>, ProxyUrlError> {
    let text = match value {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::String(text)) if text.is_empty() => return Ok(None),
        Some(Value::String(text)) => text,
        Some(_) => return Err(ProxyUrlError::NotText),
    };
    let secret = match text.strip_prefix("$secret:") {
        Some("") => return Err(ProxyUrlError::UnnamedSecret),
        Some(name) => Some(
            secrets
                .resolve(name)
                .filter(|found| !found.is_empty())
                .ok_or(ProxyUrlError::UnresolvedSecret)?,
        ),
        None => None,
    };
    let address = py_strip(secret.as_deref().unwrap_or(text));

    // Python's `urlsplit` drops these before it reads the address.
    let cleaned: String = address
        .trim_start_matches(|ch| ch <= ' ')
        .chars()
        .filter(|ch| !matches!(ch, '\t' | '\r' | '\n'))
        .collect();
    let (scheme, netloc) = urlsplit(&cleaned).map_err(|_| ProxyUrlError::Invalid)?;
    if !matches!(scheme.as_str(), "http" | "socks5" | "socks5h") {
        return Err(ProxyUrlError::Scheme);
    }
    let (credentials, host_and_port) = match netloc.rsplit_once('@') {
        Some((credentials, rest)) => (Some(credentials), rest),
        None => (None, netloc),
    };
    let host = match host_and_port.split_once('[') {
        Some((_, bracketed)) => bracketed.split(']').next(),
        None => host_and_port.split(':').next(),
    }
    .unwrap_or_default();
    if host.is_empty() || host.chars().any(py_isspace) {
        return Err(ProxyUrlError::MissingHost);
    }
    if secret.is_none() && credentials.is_some() {
        return Err(ProxyUrlError::PlainCredentials);
    }
    Ok(Some(address.to_owned()))
}

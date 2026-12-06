//! Request validation, in Python's order: method, headers, limits, then URL.

use std::net::IpAddr;

use reqwest::header::{HOST, HeaderMap, HeaderName, HeaderValue};
use reqwest::{Method, Url};

use super::{WebhookError, WebhookRequest};

/// Python `ALLOWED_METHODS`.
const ALLOWED_METHODS: [&str; 5] = ["DELETE", "GET", "PATCH", "POST", "PUT"];

/// A parsed target: the URL as sent, its host as looked up, its port, and the Host header.
pub(super) struct Target {
    pub url: Url,
    pub host: String,
    pub literal: Option<IpAddr>,
    pub port: u16,
    pub host_header: HeaderValue,
}

/// Accepts an allowed method in any ASCII case and returns it uppercased.
pub(super) fn method(method: &str) -> Result<Method, WebhookError> {
    let upper = method.to_ascii_uppercase();
    if !ALLOWED_METHODS.contains(&upper.as_str()) {
        return Err(WebhookError::MethodRefused);
    }
    Method::from_bytes(upper.as_bytes()).map_err(|_| WebhookError::MethodRefused)
}

/// Python `HEADER_NAME_PATTERN` and the CR/LF value check.
///
/// A caller's `Host` is dropped: the URL authority supplies it, as Python overrides it.
pub(super) fn headers(pairs: &[(&str, &str)]) -> Result<HeaderMap, WebhookError> {
    let mut map = HeaderMap::with_capacity(pairs.len());
    for &(name, value) in pairs {
        let token = !name.is_empty() && name.bytes().all(is_token_byte);
        if !token || value.contains(['\r', '\n']) {
            return Err(WebhookError::HeaderRefused);
        }
        let name =
            HeaderName::from_bytes(name.as_bytes()).map_err(|_| WebhookError::HeaderRefused)?;
        let value =
            HeaderValue::from_bytes(value.as_bytes()).map_err(|_| WebhookError::HeaderRefused)?;
        if name != HOST {
            map.append(name, value);
        }
    }
    Ok(map)
}

fn is_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte)
}

/// Python `_validate_limits`; a delay is a `Duration`, so it is never negative.
pub(super) fn limits(request: &WebhookRequest<'_>) -> Result<(), WebhookError> {
    let valid = !request.total_timeout.is_zero()
        && !request.attempt_timeout.is_zero()
        && request.max_response_bytes >= 1
        && request.max_attempts >= 1;
    if valid {
        Ok(())
    } else {
        Err(WebhookError::InvalidRequest)
    }
}

/// Python `_parse_url`: http or https with a host, at the explicit or scheme default port.
///
/// The Host header is Python `_host_header`: the validated host, with the port only when
/// the URL spells one, even the scheme default.
pub(super) fn target(raw: &str) -> Result<Target, WebhookError> {
    let url = Url::parse(raw).map_err(|_| WebhookError::InvalidRequest)?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(WebhookError::InvalidRequest);
    }
    let host = url
        .host_str()
        .filter(|host| !host.is_empty())
        .ok_or(WebhookError::InvalidRequest)?
        .to_owned();
    let port = url
        .port_or_known_default()
        .ok_or(WebhookError::InvalidRequest)?;
    let bare = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(&host);
    let literal = bare.parse().ok();
    let authority = if spells_port(raw) {
        format!("{host}:{port}")
    } else {
        host.clone()
    };
    let host_header =
        HeaderValue::from_str(&authority).map_err(|_| WebhookError::InvalidRequest)?;
    Ok(Target {
        url,
        host,
        literal,
        port,
        host_header,
    })
}

/// Python `SplitResult.port is not None`: the authority, after any userinfo and past an IPv6
/// bracket, carries a colon followed by digits. Only called on a URL that already parsed.
fn spells_port(raw: &str) -> bool {
    let rest = raw.split_once("//").map_or(raw, |(_, rest)| rest);
    let authority = rest.split(['/', '\\', '?', '#']).next().unwrap_or_default();
    let host_port = authority.rsplit('@').next().unwrap_or_default();
    let after_host = match host_port.find(']') {
        Some(close) => &host_port[close + 1..],
        None => host_port,
    };
    after_host
        .split_once(':')
        .is_some_and(|(_, port)| !port.is_empty())
}

#[cfg(test)]
mod tests {
    use super::{WebhookError, target};

    #[test]
    fn host_header_keeps_a_spelled_port_even_the_default() {
        let cases = [
            ("http://Hook.Example:80/x", "hook.example:80"),
            ("https://hook.example:443", "hook.example:443"),
            ("http://hook.example:8080/x?y", "hook.example:8080"),
            ("http://hook.example/x", "hook.example"),
            ("http://hook.example:/x", "hook.example"),
            ("https://user:pass@hook.example/x", "hook.example"),
            ("https://user:pass@hook.example:443/x", "hook.example:443"),
            ("http://[::1]:80/x", "[::1]:80"),
            ("http://[::1]/x", "[::1]"),
        ];
        for (url, expected) in cases {
            let parsed = target(url).expect("valid target");
            assert_eq!(parsed.host_header, expected, "{url}");
        }
    }

    #[test]
    fn url_requires_an_explicit_nonempty_authority() {
        for url in [
            "http:hook.example/path",
            "http:/hook.example/path",
            "http:///hook.example/path",
            r"http:\hook.example\path",
            "http://:80/path",
            "http://user@/path",
        ] {
            assert!(
                matches!(target(url), Err(WebhookError::InvalidRequest)),
                "{url}"
            );
        }
    }

    #[test]
    fn zero_port_uses_the_scheme_default_for_connection_and_host() {
        for (url, expected_port, expected_host) in [
            ("http://hook.example:0/", 80, "hook.example:80"),
            ("https://[::1]:0/", 443, "[::1]:443"),
        ] {
            let parsed = target(url).expect("valid target");
            assert_eq!(
                (
                    parsed.port,
                    parsed.url.port_or_known_default(),
                    parsed.host_header.to_str().expect("ASCII host header")
                ),
                (expected_port, Some(expected_port), expected_host),
                "{url}"
            );
        }
    }
}

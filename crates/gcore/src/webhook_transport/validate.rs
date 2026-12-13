//! Request validation, in Python's order: method, headers, limits, then URL.

use std::net::IpAddr;

use reqwest::header::{ACCEPT_ENCODING, HOST, HeaderMap, HeaderName, HeaderValue};
use reqwest::{Method, Url};

use super::{WebhookError, WebhookRequest, decode};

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
/// Accept-Encoding is the transport's too, replacing any caller value, so a server is
/// only ever offered the codings the transport decodes.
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
    map.insert(ACCEPT_ENCODING, HeaderValue::from_static(decode::ACCEPTED));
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
///
/// The authority must be spelled as Python splits it, so WHATWG parsing never repairs a
/// missing or empty one (`http:host`, `http:///host`). An explicit port 0 is Python's
/// `parsed.port or default`: it connects to the scheme default and is rendered in Host.
pub(super) fn target(raw: &str) -> Result<Target, WebhookError> {
    let host_port = spelled_host_port(raw).ok_or(WebhookError::InvalidRequest)?;
    let mut url = Url::parse(raw).map_err(|_| WebhookError::InvalidRequest)?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(WebhookError::InvalidRequest);
    }
    if url.port() == Some(0) {
        url.set_port(None)
            .map_err(|()| WebhookError::InvalidRequest)?;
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
    let authority = if spells_port(&host_port) {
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

/// The authority's host and port as Python `urlsplit` sees them, after its input cleanup
/// (leading C0 controls and spaces stripped, tab, CR and LF removed), without userinfo.
///
/// `None` when no `//` follows the scheme, the host is empty, or the authority holds a
/// backslash: Python keeps it in the netloc while WHATWG reads it as a slash, so the two
/// would name different hosts, and the URL is refused rather than guessed.
fn spelled_host_port(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .trim_start_matches(|c: char| c <= ' ')
        .chars()
        .filter(|c| !matches!(c, '\t' | '\r' | '\n'))
        .collect();
    let (_, rest) = cleaned.split_once(':')?;
    let authority = rest.strip_prefix("//")?.split(['/', '?', '#']).next()?;
    if authority.contains('\\') {
        return None;
    }
    let host_port = authority.rsplit('@').next()?;
    (!host_port.is_empty() && !host_port.starts_with(':')).then(|| host_port.to_owned())
}

/// Python `SplitResult.port is not None`: past any IPv6 bracket, a colon followed by digits.
fn spells_port(host_port: &str) -> bool {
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
    use reqwest::header::ACCEPT_ENCODING;

    use super::{WebhookError, headers, target};

    #[test]
    fn transport_owns_accept_encoding_over_a_caller_value() {
        let map = headers(&[("Accept-Encoding", "br"), ("accept-encoding", "zstd")])
            .expect("valid headers");
        let values: Vec<_> = map.get_all(ACCEPT_ENCODING).iter().collect();
        assert_eq!(values, ["gzip, deflate"]);
    }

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

    #[test]
    fn backslash_in_spelled_authority_is_rejected() {
        for url in [
            r"https://hooks.example.test\callback",
            r"https://first.example.test\@second.example.test/callback",
        ] {
            assert!(
                matches!(target(url), Err(WebhookError::InvalidRequest)),
                "{url}"
            );
        }
    }

    #[test]
    fn standard_authority_with_userinfo_keeps_the_host() {
        let parsed = target("https://user@hooks.example.test/callback").expect("valid target");
        assert_eq!(parsed.host, "hooks.example.test");
        assert_eq!(parsed.url.path(), "/callback");
    }
}

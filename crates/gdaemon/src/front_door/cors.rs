//! CORS for the requests the front door answers itself.
//!
//! Python's outermost `CORSMiddleware` (Starlette) answers preflights and decorates every
//! response the Python app produces. The front door decides every preflight before
//! authentication: it answers one itself only where a native family owns the path for the
//! requested method, and forwards the rest to Python unauthenticated. It decorates only the
//! responses it makes itself: native handler responses, its own refusals and the proxy's
//! own 502 and 503. Responses the backend produced already carry Python's headers and pass
//! through untouched.
//!
//! The origin list and test mode are read once when the front door starts, because both are
//! restart-bound settings in Python.

mod origin_pattern;

use axum::body::Body;
use axum::http::header::{
    ACCESS_CONTROL_ALLOW_CREDENTIALS, ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_METHODS,
    ACCESS_CONTROL_ALLOW_ORIGIN, ACCESS_CONTROL_MAX_AGE, ACCESS_CONTROL_REQUEST_HEADERS,
    ACCESS_CONTROL_REQUEST_METHOD, CONTENT_LENGTH, CONTENT_TYPE, ORIGIN, VARY,
};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, Response, StatusCode};
use serde_json::{Map, Value};

use origin_pattern::OriginPattern;

/// The origins Python allows when `cors_origins` is not configured.
pub const DEFAULT_ORIGINS: [&str; 2] = ["http://localhost:*", "https://localhost:*"];

/// Starlette's `ALL_METHODS`, which `allow_methods=["*"]` selects.
const ALL_METHODS: [&str; 8] = [
    "DELETE", "GET", "HEAD", "OPTIONS", "PATCH", "POST", "PUT", "QUERY",
];
/// `ALL_METHODS` as the preflight answer joins them.
const ALLOW_METHODS: &str = "DELETE, GET, HEAD, OPTIONS, PATCH, POST, PUT, QUERY";
/// Starlette's fixed preflight `Vary`.
const PREFLIGHT_VARY: &str = "Origin, Access-Control-Request-Method, Access-Control-Request-Headers, Access-Control-Request-Private-Network";
/// Starlette's default `max_age`.
const MAX_AGE: &str = "600";
/// Private network access is not allowed, so a preflight asking for it is refused.
const REQUEST_PRIVATE_NETWORK: HeaderName =
    HeaderName::from_static("access-control-request-private-network");

/// The CORS configuration the front door answers with: Python's `allow_origins` (the
/// entries without `*`) and `allow_origin_regex` (the entries with one), with every
/// method and header and credentials allowed.
#[derive(Clone, Debug)]
pub struct CorsPolicy {
    exact: Vec<String>,
    patterns: Vec<OriginPattern>,
}

impl Default for CorsPolicy {
    /// The policy of Python's default configuration.
    fn default() -> Self {
        Self::from_config(&DEFAULT_ORIGINS.map(str::to_owned), false)
    }
}

impl CorsPolicy {
    /// The policy for the configured `cors_origins` and `test_mode`. Test mode replaces
    /// the list with `*`, as Python does.
    pub fn from_config(origins: &[String], test_mode: bool) -> Self {
        let test_origins = ["*".to_owned()];
        let origins = if test_mode {
            &test_origins[..]
        } else {
            origins
        };
        let (patterns, exact): (Vec<&String>, Vec<&String>) =
            origins.iter().partition(|origin| origin.contains('*'));
        Self {
            exact: exact.into_iter().cloned().collect(),
            patterns: patterns
                .into_iter()
                .map(|pattern| OriginPattern::new(pattern))
                .collect(),
        }
    }

    /// The policy for the active configuration values: `cors_origins` when it is a list
    /// of strings, otherwise its default, and `test_mode` when it is true.
    pub fn from_values(values: &Map<String, Value>) -> Self {
        let configured: Option<Vec<String>> = values
            .get("cors_origins")
            .and_then(Value::as_array)
            .and_then(|origins| {
                origins
                    .iter()
                    .map(|origin| origin.as_str().map(str::to_owned))
                    .collect()
            });
        let origins = configured.unwrap_or_else(|| DEFAULT_ORIGINS.map(str::to_owned).to_vec());
        let test_mode = values.get("test_mode").and_then(Value::as_bool) == Some(true);
        Self::from_config(&origins, test_mode)
    }

    /// Whether `origin` is allowed, as Starlette's `is_allowed_origin` decides it.
    pub fn is_allowed_origin(&self, origin: &str) -> bool {
        self.patterns.iter().any(|pattern| pattern.matches(origin))
            || self.exact.iter().any(|exact| exact == origin)
    }

    /// The header value as Python reads it: latin-1 decoded.
    fn allows(&self, origin: &HeaderValue) -> bool {
        let decoded: String = origin.as_bytes().iter().copied().map(char::from).collect();
        self.is_allowed_origin(&decoded)
    }

    /// Starlette's answer to a preflight: 200 "OK", or 400 naming each failed check.
    pub fn preflight(&self, request: &HeaderMap) -> Response<Body> {
        let mut headers = HeaderMap::new();
        headers.insert(VARY, HeaderValue::from_static(PREFLIGHT_VARY));
        headers.insert(
            ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static(ALLOW_METHODS),
        );
        headers.insert(ACCESS_CONTROL_MAX_AGE, HeaderValue::from_static(MAX_AGE));
        headers.insert(
            ACCESS_CONTROL_ALLOW_CREDENTIALS,
            HeaderValue::from_static("true"),
        );
        let mut failures = Vec::new();
        match request.get(ORIGIN) {
            Some(origin) if self.allows(origin) => {
                headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, origin.clone());
            }
            _ => failures.push("origin"),
        }
        let method = request.get(ACCESS_CONTROL_REQUEST_METHOD);
        if !method.is_some_and(|method| {
            ALL_METHODS
                .iter()
                .any(|allowed| allowed.as_bytes() == method.as_bytes())
        }) {
            failures.push("method");
        }
        if let Some(requested) = request.get(ACCESS_CONTROL_REQUEST_HEADERS) {
            headers.insert(ACCESS_CONTROL_ALLOW_HEADERS, requested.clone());
        }
        if request.contains_key(REQUEST_PRIVATE_NETWORK) {
            failures.push("private-network");
        }
        let (status, body) = if failures.is_empty() {
            (StatusCode::OK, "OK".to_owned())
        } else {
            (
                StatusCode::BAD_REQUEST,
                format!("Disallowed CORS {}", failures.join(", ")),
            )
        };
        headers.insert(CONTENT_LENGTH, HeaderValue::from(body.len()));
        headers.insert(
            CONTENT_TYPE,
            HeaderValue::from_static("text/plain; charset=utf-8"),
        );
        let mut response = Response::new(Body::from(body));
        *response.status_mut() = status;
        *response.headers_mut() = headers;
        response
    }

    /// Adds Starlette's simple-response headers. A request with an `origin` gets
    /// credentials, and the origin echoed when it is allowed. Every response gets `Origin`
    /// appended to `Vary`, with or without an `origin`, as Starlette appends it.
    pub fn decorate(&self, origin: Option<&HeaderValue>, response: &mut Response<Body>) {
        let headers = response.headers_mut();
        if let Some(origin) = origin {
            headers.insert(
                ACCESS_CONTROL_ALLOW_CREDENTIALS,
                HeaderValue::from_static("true"),
            );
            if self.allows(origin) {
                headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, origin.clone());
            }
        }
        let mut vary: Vec<u8> = Vec::new();
        for value in headers.get_all(VARY) {
            vary.extend_from_slice(value.as_bytes());
            vary.extend_from_slice(b", ");
        }
        vary.extend_from_slice(b"Origin");
        if let Ok(vary) = HeaderValue::from_bytes(&vary) {
            headers.insert(VARY, vary);
        }
    }
}

/// Whether a request is a CORS preflight as Starlette tells one: OPTIONS with `Origin` and
/// `Access-Control-Request-Method`.
pub fn is_preflight(method: &Method, headers: &HeaderMap) -> bool {
    method == Method::OPTIONS
        && headers.contains_key(ORIGIN)
        && headers.contains_key(ACCESS_CONTROL_REQUEST_METHOD)
}

/// The method a preflight asks about, when it names a valid method.
pub fn requested_method(headers: &HeaderMap) -> Option<Method> {
    headers
        .get(ACCESS_CONTROL_REQUEST_METHOD)
        .and_then(|method| Method::from_bytes(method.as_bytes()).ok())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn values(value: Value) -> Map<String, Value> {
        match value {
            Value::Object(values) => values,
            _ => Map::new(),
        }
    }

    #[test]
    fn the_policy_reads_the_active_origins_and_test_mode() {
        let cases = [
            ("absent keys", json!({}), "http://localhost:3000", true),
            ("absent keys", json!({}), "https://evil.example", false),
            (
                "configured list",
                json!({"cors_origins": ["https://app.example.test"]}),
                "https://app.example.test",
                true,
            ),
            (
                "configured list",
                json!({"cors_origins": ["https://app.example.test"]}),
                "http://localhost:3000",
                false,
            ),
            (
                "empty list",
                json!({"cors_origins": []}),
                "http://localhost:3000",
                false,
            ),
            (
                "not a list of strings",
                json!({"cors_origins": ["https://app.example.test", 7]}),
                "http://localhost:3000",
                true,
            ),
            (
                "test mode",
                json!({"cors_origins": [], "test_mode": true}),
                "https://evil.example",
                true,
            ),
            (
                "test mode off",
                json!({"test_mode": false}),
                "https://evil.example",
                false,
            ),
        ];
        let observed: Vec<(&str, &str, bool)> = cases
            .iter()
            .map(|(label, config, origin, _)| {
                let policy = CorsPolicy::from_values(&values(config.clone()));
                (*label, *origin, policy.is_allowed_origin(origin))
            })
            .collect();
        let expected: Vec<(&str, &str, bool)> = cases
            .iter()
            .map(|(label, _, origin, allowed)| (*label, *origin, *allowed))
            .collect();
        assert_eq!(observed, expected);
    }

    #[test]
    fn a_non_ascii_origin_is_matched_and_echoed_as_its_bytes() {
        let policy = CorsPolicy::from_config(&["http://caf\u{e9}.example".to_owned()], false);
        let origin = HeaderValue::from_bytes(b"http://caf\xe9.example").expect("an obs-text value");
        let mut response = Response::new(Body::empty());
        policy.decorate(Some(&origin), &mut response);
        assert_eq!(
            response.headers().get(ACCESS_CONTROL_ALLOW_ORIGIN),
            Some(&origin)
        );
    }
}

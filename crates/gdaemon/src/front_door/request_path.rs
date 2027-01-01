//! The request path as Python reads it.
//!
//! uvicorn percent-decodes the request target's path once, with `urllib.parse.unquote`
//! (UTF-8, invalid bytes replaced), before Starlette routes it and Python's middleware reads
//! it. The front door matches native claims, the route table, preflight ownership, admission
//! and the class B decision on that decoded form. A native handler is given a URI that
//! spells the decoded path; whatever is forwarded to Python keeps the raw target it arrived
//! with. A path with no `%` decodes to itself, so its request takes none of these steps.

use std::borrow::Cow;

use axum::body::Body;
use axum::http::uri::PathAndQuery;
use axum::http::{Extensions, Request, Response, StatusCode, Uri};

use super::health::json_response;

/// A request's decoded path, which the front door records before routing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedPath {
    path: String,
    escaped_slash: bool,
    valid: bool,
}

impl DecodedPath {
    /// Decodes `raw` as `urllib.parse.unquote` does: each `%` followed by two hex digits is
    /// one byte, any other `%` stays literal, and bytes that are not UTF-8 are replaced.
    pub fn decode(raw: &str) -> Self {
        if !raw.contains('%') {
            return Self {
                path: raw.to_owned(),
                escaped_slash: false,
                valid: true,
            };
        }
        let input = raw.as_bytes();
        let mut bytes = Vec::with_capacity(input.len());
        let mut escaped_slash = false;
        let mut valid = true;
        let mut index = 0;
        while index < input.len() {
            let escaped = (input[index] == b'%')
                .then(|| input.get(index + 1..index + 3))
                .flatten()
                // Two ASCII hex digits only, as `unquote` requires: `from_str_radix` alone
                // would also take a leading `+`.
                .filter(|hex| hex.iter().all(u8::is_ascii_hexdigit))
                .and_then(|hex| std::str::from_utf8(hex).ok())
                .and_then(|hex| u8::from_str_radix(hex, 16).ok());
            match escaped {
                Some(byte) => {
                    escaped_slash |= byte == b'/';
                    valid &= byte != 0;
                    bytes.push(byte);
                    index += 3;
                }
                None => {
                    bytes.push(input[index]);
                    index += 1;
                }
            }
        }
        let path = match String::from_utf8(bytes) {
            Ok(path) => path,
            Err(error) => {
                valid = false;
                String::from_utf8_lossy(error.as_bytes()).into_owned()
            }
        };
        Self {
            path,
            escaped_slash,
            valid,
        }
    }

    pub fn as_str(&self) -> &str {
        &self.path
    }

    /// Whether the decoded path names the raw one unambiguously: no escape decoded to `/`
    /// or NUL, and the decoded bytes are UTF-8.
    pub fn round_trips(&self) -> bool {
        self.valid && !self.escaped_slash
    }

    pub(crate) fn only_escaped_slash(&self) -> bool {
        self.valid && self.escaped_slash
    }
}

/// The target a request arrived with, kept while its URI spells the decoded path.
#[derive(Clone, Debug)]
struct RawTarget(Uri);

/// The decoded path of `request`: the one the front door recorded, or else its own.
pub fn of<B>(request: &Request<B>) -> Cow<'_, str> {
    if let Some(decoded) = request.extensions().get::<DecodedPath>() {
        return Cow::Borrowed(decoded.as_str());
    }
    let raw = request.uri().path();
    if raw.contains('%') {
        Cow::Owned(DecodedPath::decode(raw).path)
    } else {
        Cow::Borrowed(raw)
    }
}

/// Gives `request` a URI that spells its decoded path, for a native handler or router,
/// and keeps the raw target for any forward. A path that does not round-trip, or that
/// decodes to itself, keeps its URI.
pub fn for_native<B>(mut request: Request<B>) -> Request<B> {
    if !request.uri().path().contains('%') || request.extensions().get::<RawTarget>().is_some() {
        return request;
    }
    let decoded = DecodedPath::decode(request.uri().path());
    if !decoded.round_trips() || decoded.as_str() == request.uri().path() {
        return request;
    }
    let mut target = spell(decoded.as_str());
    if let Some(query) = request.uri().query() {
        target.push('?');
        target.push_str(query);
    }
    let mut parts = request.uri().clone().into_parts();
    let Ok(path_and_query) = PathAndQuery::try_from(target) else {
        return request;
    };
    parts.path_and_query = Some(path_and_query);
    let Ok(uri) = Uri::from_parts(parts) else {
        return request;
    };
    let raw = std::mem::replace(request.uri_mut(), uri);
    request.extensions_mut().insert(RawTarget(raw));
    request
}

/// Puts back the raw target `for_native` kept, if any.
pub fn restore(uri: &mut Uri, extensions: &mut Extensions) {
    if let Some(RawTarget(raw)) = extensions.remove::<RawTarget>() {
        *uri = raw;
    }
}

/// The raw target `for_native` kept, if any.
pub fn raw_target(extensions: &Extensions) -> Option<&Uri> {
    extensions.get::<RawTarget>().map(|raw| &raw.0)
}

/// The answer for a path that does not round-trip under a native claim or route.
pub fn refused() -> Response<Body> {
    json_response(
        StatusCode::BAD_REQUEST,
        serde_json::json!({"detail": "Invalid request path"}),
        false,
    )
}

/// A URI path spelling `decoded`: unreserved characters, sub-delimiters, `:`, `@` and `/`
/// stay as they are, and every other byte, `%` among them, is escaped.
fn spell(decoded: &str) -> String {
    let mut spelled = String::with_capacity(decoded.len());
    for byte in decoded.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=:@/".contains(&byte) {
            spelled.push(char::from(byte));
        } else {
            spelled.push_str(&format!("%{byte:02X}"));
        }
    }
    spelled
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decoded(raw: &str) -> (String, bool) {
        let decoded = DecodedPath::decode(raw);
        (decoded.as_str().to_owned(), decoded.round_trips())
    }

    #[test]
    fn decodes_as_unquote_does() {
        let rows = [
            ("/mcp", ("/mcp", true)),
            ("/%6Dcp", ("/mcp", true)),
            ("/%6dcp", ("/mcp", true)),
            ("/%256Dcp", ("/%6Dcp", true)),
            ("/a%zzb%4", ("/a%zzb%4", true)),
            ("/%+6", ("/%+6", true)),
            ("/a%+Fb", ("/a%+Fb", true)),
            ("/a%-1b", ("/a%-1b", true)),
            ("/a%+0", ("/a%+0", true)),
            ("/a+b", ("/a+b", true)),
            ("/%C3%A9", ("/\u{e9}", true)),
            ("/a%2Fb", ("/a/b", false)),
            ("/a%2fb", ("/a/b", false)),
            ("/a%00", ("/a\0", false)),
            ("/a%FF", ("/a\u{fffd}", false)),
            ("/%C3%28", ("/\u{fffd}(", false)),
        ];
        let actual: Vec<_> = rows.iter().map(|(raw, _)| decoded(raw)).collect();
        let expected: Vec<_> = rows
            .iter()
            .map(|(_, (path, round_trips))| ((*path).to_owned(), *round_trips))
            .collect();
        assert_eq!(actual, expected);
    }

    fn native_target(raw: &str) -> (String, Option<String>) {
        let request = Request::get(raw).body(()).expect("a request");
        let mut native = for_native(request);
        let spelled = native.uri().to_string();
        let (mut parts, ()) = native.into_parts();
        restore(&mut parts.uri, &mut parts.extensions);
        native = Request::from_parts(parts, ());
        let restored = (native.uri().to_string() != spelled).then(|| native.uri().to_string());
        (spelled, restored)
    }

    #[test]
    fn a_native_uri_spells_the_decoded_path_and_the_raw_target_comes_back() {
        let rows = [
            (
                "/api/x/%69tem?q=%41",
                ("/api/x/item?q=%41", Some("/api/x/%69tem?q=%41")),
            ),
            ("/api/x/%2569tem", ("/api/x/%2569tem", None)),
            ("/api/x/a%20b", ("/api/x/a%20b", None)),
            ("/api/x/%C3%A9", ("/api/x/%C3%A9", None)),
            ("/api/x/item", ("/api/x/item", None)),
            ("/api/x/a%2Fb", ("/api/x/a%2Fb", None)),
        ];
        let actual: Vec<_> = rows.iter().map(|(raw, _)| native_target(raw)).collect();
        let expected: Vec<_> = rows
            .iter()
            .map(|(_, (spelled, restored))| ((*spelled).to_owned(), restored.map(str::to_owned)))
            .collect();
        assert_eq!(actual, expected);
    }
}

//! The class B cookie: a process-bound, revocable session confined to
//! one project and run, verified the way Python's `BrowserSessions` verifies it.
//!
//! The registry signs each token with a random key held for this process and keeps the
//! active sessions in memory. While Python owns class B, the front door declines the
//! native claim for any request that carries such a cookie, so Python serves it.

use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderMap, HeaderValue, Method, Response, StatusCode};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use gobby_core::admission::{AgentClaims, Refusal};
use gobby_core::route_family::BoxFut;
use hmac::{Hmac, Mac};
use rand::RngCore;
use rand::rngs::OsRng;
use sha2::Sha256;

pub use super::confine::confine;
pub use super::cookie::BROWSER_COOKIE_PREFIX;
use super::cookie::{py_strip, session_cookie, token_hash};
use super::is_protected;
use crate::ui_serving::config::is_loopback_address;
pub use gobby_core::admission::selectors_match;

/// How long a minted session stays valid, in seconds.
pub const SESSION_SECONDS: f64 = 3600.0;

/// The most sessions held at once; minting past it evicts the oldest.
pub const ACTIVE_LIMIT: usize = 1024;

/// The longest token the registry reads, in characters.
pub const TOKEN_LIMIT: usize = 8192;

/// Native-only loopback surfaces that Python never served; class B never applies there.
const INTERNAL_PREFIX: &str = "/api/internal/";

/// Which side owns class B cookies. While Python owns them, the front door declines the
/// native claim for a request that carries one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BrowserTestingOwner {
    /// Python mints and verifies class B cookies (the compiled default).
    #[default]
    Python,
    /// The native registry verifies class B cookies.
    Native,
}

/// The front door's class B configuration: Python's ownership, or the native registry and
/// the liveness check it decides by.
#[derive(Clone, Default)]
pub enum BrowserTesting {
    /// Python owns class B; the front door declines every class B candidate.
    #[default]
    Python,
    /// The native registry decides class B candidates.
    Native {
        /// The sessions the native side minted.
        registry: Arc<BrowserTestingRegistry>,
        /// The backing capability's liveness, read on every request.
        liveness: Arc<dyn CapabilityLiveness>,
    },
}

/// The wall clock the registry reads, in Unix seconds.
pub type Clock = Arc<dyn Fn() -> f64 + Send + Sync>;

/// An active session: the user it was minted for and the capability that backs it.
#[derive(Clone, Debug, PartialEq)]
pub struct BrowserSession {
    /// The user the cookie was minted for.
    pub user_id: String,
    /// The capability the cookie is confined by.
    pub claims: AgentClaims,
    /// Expiry, in Unix seconds.
    pub expires_at: f64,
}

/// The active sessions keyed by token body, with their mint order for eviction. Each
/// session keeps its token's SHA-256, and `hashes` maps that digest back to the body, so
/// a credential the hub holds only by digest finds its session.
#[derive(Default)]
struct Active {
    sessions: HashMap<String, (u64, BrowserSession, String)>,
    hashes: HashMap<String, String>,
    order: BTreeMap<u64, String>,
    next: u64,
}

impl Active {
    fn remove(&mut self, body: &str) {
        if let Some((seq, _, hash)) = self.sessions.remove(body) {
            self.order.remove(&seq);
            self.hashes.remove(&hash);
        }
    }
}

/// The process's class B sessions and their signing key.
pub struct BrowserTestingRegistry {
    key: [u8; 32],
    clock: Clock,
    active: Mutex<Active>,
}

impl BrowserTestingRegistry {
    /// A registry with a fresh random key, reading the system clock.
    pub fn new() -> Self {
        Self::with_clock(Arc::new(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0.0, |elapsed| elapsed.as_secs_f64())
        }))
    }

    /// A registry with a fresh random key, reading `clock`.
    pub fn with_clock(clock: Clock) -> Self {
        let mut key = [0u8; 32];
        OsRng.fill_bytes(&mut key);
        Self {
            key,
            clock,
            active: Mutex::new(Active::default()),
        }
    }

    /// Mints a token for `user_id`, confined by `claims`: the base64url payload Python
    /// writes, signed with HMAC-SHA256 in lowercase hex.
    pub fn mint(&self, user_id: &str, claims: &AgentClaims) -> String {
        let expires_at = (self.clock)() + SESSION_SECONDS;
        let mut id = [0u8; 24];
        OsRng.fill_bytes(&mut id);
        // Python's `agent_run_id or managed_execution_id`: an empty run id counts as absent.
        let run_id = match &claims.agent_run_id {
            Some(run) if !run.is_empty() => Some(run.as_str()),
            _ => claims.managed_execution_id.as_deref(),
        };
        // `json.dumps(payload, sort_keys=True)`: sorted keys and Python's separators. The
        // expiry is a Unix timestamp, whose `Debug` form is Python's float `repr`.
        let payload = format!(
            "{{\"exp\": {expires_at:?}, \"id\": {}, \"kind\": \"browser-testing\", \
             \"project_id\": {}, \"run_id\": {}, \"session_id\": {}, \"user_id\": {}}}",
            py_json_str(&URL_SAFE_NO_PAD.encode(id)),
            py_json_str(&claims.project_id),
            run_id.map_or_else(|| "null".to_owned(), py_json_str),
            py_json_str(&claims.session_id),
            py_json_str(user_id),
        );
        let body = URL_SAFE_NO_PAD.encode(payload.as_bytes());
        let signature = self.sign(&body);
        let session = BrowserSession {
            user_id: user_id.to_owned(),
            claims: claims.clone(),
            expires_at,
        };
        let token = format!("{BROWSER_COOKIE_PREFIX}{body}.{signature}");
        let hash = token_hash(&token);
        let now = (self.clock)();
        let mut active = self.lock();
        let expired: Vec<String> = active
            .sessions
            .iter()
            .filter(|(_, (_, held, _))| held.expires_at <= now)
            .map(|(body, _)| body.clone())
            .collect();
        for body in expired {
            active.remove(&body);
        }
        if active.sessions.len() >= ACTIVE_LIMIT
            && let Some(oldest) = active.order.values().next().cloned()
        {
            active.remove(&oldest);
        }
        let seq = active.next;
        active.next += 1;
        active.order.insert(seq, body.clone());
        active.hashes.insert(hash.clone(), body.clone());
        active.sessions.insert(body.clone(), (seq, session, hash));
        token
    }

    /// The live session whose token has SHA-256 `hash`, if it has not expired. The digest
    /// names only a token this registry minted, so no signature is read. An expired entry
    /// is dropped on read, as `get` drops it.
    pub fn get_by_hash(&self, hash: &str) -> Option<BrowserSession> {
        let now = (self.clock)();
        let mut active = self.lock();
        let body = active.hashes.get(hash)?.clone();
        if let Some((_, session, _)) = active.sessions.get(&body)
            && session.expires_at > now
        {
            return Some(session.clone());
        }
        active.remove(&body);
        None
    }

    /// The live session `token` names, if its signature holds and it has not expired. An
    /// expired entry is dropped on read, as Python drops it.
    pub fn get(&self, token: &str) -> Option<BrowserSession> {
        let rest = token.strip_prefix(BROWSER_COOKIE_PREFIX)?;
        if token.chars().count() > TOKEN_LIMIT {
            return None;
        }
        let (body, signature) = rest.split_once('.')?;
        if !constant_time_eq(signature.as_bytes(), self.sign(body).as_bytes()) {
            return None;
        }
        let now = (self.clock)();
        let mut active = self.lock();
        if let Some((_, session, _)) = active.sessions.get(body)
            && session.expires_at > now
        {
            return Some(session.clone());
        }
        active.remove(body);
        None
    }

    /// Ends the session `token` names. The signature is not checked, as in Python.
    pub fn revoke(&self, token: &str) {
        let rest = token.strip_prefix(BROWSER_COOKIE_PREFIX).unwrap_or(token);
        let body = rest.split_once('.').map_or(rest, |(body, _)| body);
        self.lock().remove(body);
    }

    fn sign(&self, body: &str) -> String {
        let Ok(mut mac) = <Hmac<Sha256> as Mac>::new_from_slice(&self.key) else {
            unreachable!("HMAC accepts a key of any length");
        };
        mac.update(body.as_bytes());
        mac.finalize()
            .into_bytes()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    fn lock(&self) -> MutexGuard<'_, Active> {
        self.active.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Default for BrowserTestingRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// Byte equality whose time depends only on the lengths, as `hmac.compare_digest`.
pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |diff, (x, y)| diff | (x ^ y)) == 0
}

/// A JSON string as Python's `json.dumps` writes it with `ensure_ascii`.
fn py_json_str(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            ' '..='~' => out.push(c),
            _ => {
                let mut units = [0u16; 2];
                for unit in c.encode_utf16(&mut units) {
                    out.push_str(&format!("\\u{unit:04x}"));
                }
            }
        }
    }
    out.push('"');
    out
}

/// Whether the request is a class B candidate: the last `gobby_session` value starts with
/// the class B prefix, and the path is not under `/api/internal/`.
pub fn class_b_candidate(headers: &HeaderMap, path: &str) -> bool {
    !path.starts_with(INTERNAL_PREFIX)
        && session_cookie(headers).is_some_and(|token| token.starts_with(BROWSER_COOKIE_PREFIX))
}

/// Python's `browser_route_allowed`: the routes a class B session may reach. The rule lives
/// in the shared admission contract, where the families that decide class B read it too.
pub fn route_allowed(method: &Method, path: &str) -> bool {
    gobby_core::admission::browser_route_allowed(method, path)
}

/// The WebSocket route a class B session may reach: Python takes its upgrade at `/ws`
/// alone, whatever the method.
pub fn upgrade_allowed(path: &str) -> bool {
    path == "/ws"
}

/// Whether the capability behind a class B session is still live, read on every request.
pub trait CapabilityLiveness: Send + Sync {
    /// True while the session, agent run or managed execution `claims` names is live.
    fn is_live<'a>(&'a self, claims: &'a AgentClaims) -> BoxFut<'a, bool>;
}

/// The inputs of a class B decision.
pub struct ClassBRequest<'a> {
    /// The `gobby_session` cookie value.
    pub token: &'a str,
    /// The request method.
    pub method: &'a Method,
    /// The request path.
    pub path: &'a str,
    /// True for a WebSocket upgrade.
    pub websocket: bool,
    /// The peer observed on the socket, if any.
    pub peer: Option<IpAddr>,
    /// The `Host` header value, if any.
    pub host: Option<&'a str>,
    /// The local address of the listener that accepted the request, if known. The host is
    /// read from it when the `Host` header is absent, unparsable or names an invalid port,
    /// as Starlette's `URL` falls back to the ASGI `server` address.
    pub local: Option<SocketAddr>,
}

/// The class B decision in Python's order: the registry entry, the backing capability's
/// liveness, a loopback peer and Host, then the route.
pub async fn decide(
    registry: &BrowserTestingRegistry,
    liveness: &dyn CapabilityLiveness,
    request: &ClassBRequest<'_>,
) -> Result<BrowserSession, Refusal> {
    let session_invalid = || Refusal::new(StatusCode::UNAUTHORIZED, Some("session_invalid"));
    let Some(session) = registry.get(request.token) else {
        return Err(session_invalid());
    };
    if !liveness.is_live(&session.claims).await {
        return Err(session_invalid());
    }
    let peer_loopback = request
        .peer
        .is_some_and(|peer| peer.to_canonical().is_loopback());
    let host_loopback =
        hostname(request.host, request.local).is_some_and(|host| is_loopback_host(&host));
    let route = if request.websocket {
        upgrade_allowed(request.path)
    } else {
        route_allowed(request.method, request.path)
    };
    if !(peer_loopback && host_loopback && route) {
        return Err(Refusal::new(
            StatusCode::FORBIDDEN,
            Some("browser_authority_refused"),
        ));
    }
    Ok(session)
}

/// `request.url.hostname` as Starlette builds the URL: from the `Host` header when it
/// parses with a valid port, otherwise from the listener's address, otherwise none.
pub(crate) fn hostname(host: Option<&str>, local: Option<SocketAddr>) -> Option<String> {
    if let Some(parsed) = host.and_then(usable_host) {
        // `urlsplit(...).hostname`: brackets dropped, lowercased, empty reads as none.
        let bare = parsed
            .host
            .strip_prefix('[')
            .and_then(|inner| inner.strip_suffix(']'))
            .unwrap_or(parsed.host);
        return (!bare.is_empty()).then(|| bare.to_ascii_lowercase());
    }
    local.map(|address| address.ip().to_string())
}

/// `request.url.netloc` as Starlette builds the URL: a usable `Host` header as it was sent,
/// otherwise the listener's address without its scheme's `default_port`, otherwise none.
pub(crate) fn netloc(
    host: Option<&str>,
    local: Option<SocketAddr>,
    default_port: u16,
) -> Option<String> {
    if let Some(host) = host.filter(|host| usable_host(host).is_some()) {
        return Some(host.to_owned());
    }
    let address = local?;
    let ip = match address.ip() {
        IpAddr::V4(ip) => ip.to_string(),
        IpAddr::V6(ip) => format!("[{ip}]"),
    };
    Some(if address.port() == default_port {
        ip
    } else {
        format!("{ip}:{}", address.port())
    })
}

/// The `Host` header Starlette builds a URL from: one that parses, with a valid port.
fn usable_host(header: &str) -> Option<ParsedHost<'_>> {
    parse_host_header(header).filter(|parsed| parsed.port.is_none_or(valid_port))
}

/// A `Host` header split as Starlette's `parse_host_header` splits it.
struct ParsedHost<'a> {
    host: &'a str,
    port: Option<&'a str>,
}

/// Starlette's `_HOST_RE`, case-insensitive: a registered name, or a bracketed IPv6 or
/// future literal, then an optional numeric port. The header reaches it decoded as
/// latin-1, where no character outside ASCII case-folds into the pattern's ranges.
fn parse_host_header(header: &str) -> Option<ParsedHost<'_>> {
    let (host, rest) = if let Some(after_open) = header.strip_prefix('[') {
        let close = after_open.find(']')?;
        let inner = &after_open[..close];
        if !(ipv6_literal(inner) || future_literal(inner)) {
            return None;
        }
        (&header[..close + 2], &after_open[close + 1..])
    } else {
        let end = header.find(':').unwrap_or(header.len());
        let name = &header[..end];
        if name.is_empty() || !name.bytes().all(reg_name_byte) {
            return None;
        }
        (name, &header[end..])
    };
    let port = if rest.is_empty() {
        None
    } else {
        let digits = rest.strip_prefix(':')?;
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        Some(digits)
    };
    Some(ParsedHost { host, port })
}

/// `[a-z0-9._~%!$&'()*+,;=-]`, case-insensitive.
fn reg_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"._~%!$&'()*+,;=-".contains(&byte)
}

/// `[a-f0-9]*:[a-f0-9.:]+`, which `IPv6Address` must then accept.
fn ipv6_literal(inner: &str) -> bool {
    let Some((head, tail)) = inner.split_once(':') else {
        return false;
    };
    head.bytes().all(|b| b.is_ascii_hexdigit())
        && !tail.is_empty()
        && tail
            .bytes()
            .all(|b| b.is_ascii_hexdigit() || b == b'.' || b == b':')
        && inner.parse::<Ipv6Addr>().is_ok()
}

/// `v[a-f0-9]+\.[a-z0-9._~!$&'()*+,;=:-]+`, with a lowercase `v`.
fn future_literal(inner: &str) -> bool {
    let Some((version, tail)) = inner
        .strip_prefix('v')
        .and_then(|rest| rest.split_once('.'))
    else {
        return false;
    };
    !version.is_empty()
        && version.bytes().all(|b| b.is_ascii_hexdigit())
        && !tail.is_empty()
        && tail
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._~!$&'()*+,;=:-".contains(&b))
}

/// `ParsedHost.is_valid_port`: leading zeros dropped, at most five digits, at most 65535.
fn valid_port(port: &str) -> bool {
    let digits = port.trim_start_matches('0');
    digits.len() <= 5 && digits.parse::<u32>().unwrap_or(0) <= 65535
}

/// Python's `is_loopback_host` (`src/gobby/config/bootstrap.py:298-306`): `localhost`, or a
/// loopback IP literal, with either bracket dropped by itself. An IPv4-mapped loopback
/// address counts, as it does in Python 3.13 and later.
pub(crate) fn is_loopback_host(host: &str) -> bool {
    let stripped = py_strip(host);
    if stripped.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let bare = stripped.strip_prefix('[').unwrap_or(stripped);
    let bare = bare.strip_suffix(']').unwrap_or(bare);
    is_loopback_address(bare)
}

/// What the front door does with a class B decision on one route.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClassBGate {
    /// The session is admitted; the confinement checks run next.
    Admit,
    /// The request reaches its handler unauthenticated.
    PassThrough,
    /// The answer is `{"authenticated": false}`.
    StatusUnauthenticated,
    /// The request is refused.
    Refuse(Refusal),
}

/// The disposition of a class B decision on `method` and `path`, as Python's
/// `AuthMiddleware` disposes of a request that carries a class B cookie: sign-in always
/// bypasses, a stale logout reaches its handler, a refused status answers
/// `{"authenticated": false}`, a refusal is answered under the protected prefixes, and
/// anything else passes through unauthenticated.
pub fn gate(method: &Method, path: &str, decision: &Result<BrowserSession, Refusal>) -> ClassBGate {
    if path == "/api/auth/sign-in" {
        return ClassBGate::PassThrough;
    }
    let refusal = match decision {
        Ok(_) => return ClassBGate::Admit,
        Err(refusal) => refusal,
    };
    if method == Method::POST
        && path == "/api/auth/logout"
        && refusal.code == Some("session_invalid")
    {
        return ClassBGate::PassThrough;
    }
    if path == "/api/auth/status" {
        return ClassBGate::StatusUnauthenticated;
    }
    if is_protected(path) {
        return ClassBGate::Refuse(refusal.clone());
    }
    ClassBGate::PassThrough
}

/// The `/api/auth/status` answer for a refused class B cookie.
pub fn unauthenticated_status() -> Response<Body> {
    let mut response = Response::new(Body::from(r#"{"authenticated":false}"#));
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every answer is Python 3.14.3's `is_loopback_host` (`src/gobby/config/bootstrap.py:298-306`)
    /// for the same text: either bracket is dropped by itself, then `ipaddress.ip_address` reads
    /// the rest, with an IPv6 scope that is not empty and holds no `%` and no `/`.
    #[test]
    fn is_loopback_host_reads_scopes_brackets_and_mapped_addresses_as_python_does() {
        let cases = [
            // A scoped IPv6 loopback.
            ("::1%x", true),
            ("::1%25x", true),
            ("::1%lo0", true),
            ("::1%1", true),
            ("::1% x", true),
            ("::1%\u{e9}", true),
            ("[::1%x]", true),
            ("[::1%25x]", true),
            ("[::1%[]", true),
            ("::1%x]", true),
            (" [::1%x] ", true),
            ("::ffff:127.0.0.1%x", true),
            // A malformed scope, or one on an address that takes none.
            ("::1%", false),
            ("[::1%]", false),
            ("::1%]", false),
            ("::1% ", false),
            ("::1%%", false),
            ("::1%%x", false),
            ("::1%x%y", false),
            ("::1%x/64", false),
            ("[::1]%x", false),
            ("%x", false),
            ("127.0.0.1%x", false),
            ("[127.0.0.1%x]", false),
            ("localhost%x", false),
            // A scope on an address that is not loopback.
            ("::2%x", false),
            ("fe80::1%x", false),
            ("::ffff:10.0.0.5%x", false),
            // Names, addresses and brackets with no scope.
            ("localhost", true),
            ("LocalHost", true),
            ("127.0.0.1", true),
            ("127.9.8.7", true),
            ("::1", true),
            ("0:0:0:0:0:0:0:1", true),
            ("[127.0.0.1]", true),
            ("[::1]", true),
            ("[::1", true),
            ("::1]", true),
            ("::ffff:127.0.0.1", true),
            ("::ffff:7f00:1", true),
            ("[::ffff:127.0.0.1]", true),
            ("[localhost]", false),
            ("localhost.", false),
            ("[[::1]]", false),
            ("[ ::1 ]", false),
            ("::1/128", false),
            ("127.0.0.01", false),
            ("127.1", false),
            ("127.0.0.1, 127.0.0.1", false),
            ("::ffff:10.0.0.5", false),
            ("::127.0.0.1", false),
            ("::", false),
            ("0.0.0.0", false),
            ("10.0.0.5", false),
            ("128.0.0.1", false),
            ("gobby.example", false),
            ("[]", false),
            (" ", false),
            ("", false),
        ];
        let native = cases.map(|(host, _)| (host, is_loopback_host(host)));
        assert_eq!(native, cases);
    }

    /// The characters around an address that `is_loopback_host` (`src/gobby/config/bootstrap.py:300`)
    /// drops are those `str.strip` drops, as Python 3.14.3 answers for every code point. They are
    /// Unicode's `White_Space`, which `str::trim` drops, and U+001C to U+001F, which it keeps.
    #[test]
    fn is_loopback_host_strips_the_whitespace_python_str_strip_does() {
        let python: Vec<u32> = (0x09..=0x0d)
            .chain(0x1c..=0x20)
            .chain([0x85, 0xa0, 0x1680])
            .chain(0x2000..=0x200a)
            .chain([0x2028, 0x2029, 0x202f, 0x205f, 0x3000])
            .collect();
        let native: Vec<u32> = ('\0'..=char::MAX)
            .filter(|space| is_loopback_host(&format!("{space}127.0.0.1{space}")))
            .map(u32::from)
            .collect();
        assert_eq!(native, python);
    }
}

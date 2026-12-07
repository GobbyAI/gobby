//! Signed requests for a spawned seat's restart and protected-run preflight (rulings R16, R24).
//!
//! The native twin of `src/gobby/runtime_grants/signed_request.py` and of
//! `AuthService.admit_signed_request` (auth_service.py:495-535). The seat asks for a single-use
//! nonce, derives a key from its own capability signature, and MACs the operation, the request,
//! the nonce and the payload. The daemon recomputes the signature from the payload.
//!
//! The store is one per process, as Python's is. A nonce can be spent only in the process that
//! issued it, so the issuer and every spender engage the native path only while
//! [`native_owner`] is true.

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use axum::http::{HeaderMap, Method};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use gobby_core::capability_signing_key::CapabilitySigningKey;
use gobby_core::capability_token::{AGENT_TOKEN_VERSION, TokenClaims, classify_agent_token};
use gobby_core::json::{COMPACT, Json, dumps};
use openssl::error::ErrorStack;
use openssl::sha::sha256;
use url::form_urlencoded;

use crate::challenge::hmac_sha256;

const LABEL: &str = "gobby-managed-signed-request-v1";
pub const PAYLOAD_HEADER: &str = "x-gobby-signed-payload";
pub const NONCE_HEADER: &str = "x-gobby-signed-nonce";
pub const MAC_HEADER: &str = "x-gobby-signed-mac";

/// Python's `NONCE_TTL_SECONDS` and `NONCE_CAPACITY`.
const NONCE_TTL: Duration = Duration::from_secs(30);
const NONCE_CAPACITY: usize = 256;

/// Python's `_SIGNED_ROUTES`: the routes that take a signed request, and the operation each names.
const SIGNED_ROUTES: [(Method, &str, &str); 2] = [
    (Method::POST, "/api/admin/restart", "restart"),
    (
        Method::GET,
        "/api/admin/cron/protected-runs",
        "protected-runs",
    ),
];

/// The operation a signed request on `method` `path` names, or `None` for a route that takes no
/// signed request.
pub fn route_operation(method: &Method, path: &str) -> Option<&'static str> {
    SIGNED_ROUTES
        .iter()
        .find(|(route_method, route_path, _)| route_method == method && *route_path == path)
        .map(|(_, _, operation)| *operation)
}

/// The agent bearer a signed `payload` encodes under `key`, and its signature, from which the
/// request MAC key derives. The daemon recomputes both from the payload; the bearer is never
/// read from the request.
pub fn signed_bearer(
    key: &CapabilitySigningKey,
    payload: &str,
) -> Result<(String, Vec<u8>), ErrorStack> {
    let signed = format!("{AGENT_TOKEN_VERSION}.{payload}");
    let signature = hmac_sha256(key.as_bytes(), signed.as_bytes())?;
    let token = format!("{signed}.{}", URL_SAFE_NO_PAD.encode(&signature));
    Ok((token, signature))
}

/// One request as the route received it. `now` is Unix seconds, against which the capability's
/// expiry is read.
pub struct SignedRequest<'a> {
    pub method: &'a Method,
    pub path: &'a str,
    pub query: Option<&'a str>,
    pub headers: &'a HeaderMap,
    pub body: &'a [u8],
    pub now: i64,
}

/// What `admit_signed_request` decides.
#[derive(Debug, PartialEq, Eq)]
pub enum SignedVerdict {
    Admitted(TokenClaims),
    /// The route takes no signed request: 401 `missing_auth`.
    NotSigned,
    /// The proof, the payload or the nonce does not hold: 401 `signed_request_rejected`.
    Rejected,
    /// The capability verifies and its owner is not live: 401 `run_inactive`.
    RunInactive,
}

/// A live nonce: when it expires, and the digest of the payload it was issued for.
struct Issued {
    expires_at: Instant,
    payload: [u8; 32],
}

/// Single-use nonces, each bound to the payload it was issued for and valid for 30 seconds.
pub struct SignedRequests {
    issued: Mutex<HashMap<String, Issued>>,
    clock: Box<dyn Fn() -> Instant + Send + Sync>,
}

impl SignedRequests {
    /// A store that reads its time from `clock`, which never goes back.
    pub fn new(clock: impl Fn() -> Instant + Send + Sync + 'static) -> Self {
        Self {
            issued: Mutex::new(HashMap::new()),
            clock: Box::new(clock),
        }
    }

    /// A fresh nonce for `payload`, or `None` when the store is full.
    pub fn issue(&self, payload: &str) -> Result<Option<String>, ErrorStack> {
        let mut issued = self.issued.lock().unwrap_or_else(PoisonError::into_inner);
        let now = (self.clock)();
        issued.retain(|_, nonce| now < nonce.expires_at);
        if issued.len() >= NONCE_CAPACITY {
            return Ok(None);
        }
        let mut bytes = [0u8; 32];
        openssl::rand::rand_bytes(&mut bytes)?;
        let nonce = URL_SAFE_NO_PAD.encode(bytes);
        issued.insert(
            nonce.clone(),
            Issued {
                expires_at: now + NONCE_TTL,
                payload: sha256(payload.as_bytes()),
            },
        );
        Ok(Some(nonce))
    }

    /// Spend `nonce`. A nonce is single-use whether or not it matches `payload`.
    fn consume(&self, nonce: &str, payload: &str) -> bool {
        let mut issued = self.issued.lock().unwrap_or_else(PoisonError::into_inner);
        let now = (self.clock)();
        issued.remove(nonce).is_some_and(|entry| {
            now < entry.expires_at
                && openssl::memcmp::eq(&entry.payload, &sha256(payload.as_bytes()))
        })
    }

    /// `admit_signed_request` in the order of Python's D68 branch (ruling d6443351): the payload
    /// verifies, the MAC matches, the nonce is spent, and only then is liveness read. A forged
    /// request cannot burn a seat's nonce or learn whether its run is live; a genuine proof for an
    /// inactive run spends its nonce and answers `RunInactive`. `live` is the front door's
    /// capability liveness, which reads a failed lookup as not live.
    pub async fn admit<F, Fut>(
        &self,
        request: &SignedRequest<'_>,
        key: Option<&CapabilitySigningKey>,
        live: F,
    ) -> Result<SignedVerdict, ErrorStack>
    where
        F: FnOnce(TokenClaims) -> Fut,
        Fut: Future<Output = bool>,
    {
        let Some(operation) = route_operation(request.method, request.path) else {
            return Ok(SignedVerdict::NotSigned);
        };
        let (method, path) = (request.method, request.path);
        let payload = header(request.headers, PAYLOAD_HEADER);
        let nonce = header(request.headers, NONCE_HEADER);
        let presented = header(request.headers, MAC_HEADER);
        let (Some(key), false) = (
            key,
            payload.is_empty() || nonce.is_empty() || presented.is_empty(),
        ) else {
            return Ok(SignedVerdict::Rejected);
        };
        let (token, signature) = signed_bearer(key, &payload)?;
        let Ok(claims) = classify_agent_token(&token, Some(key), request.now) else {
            return Ok(SignedVerdict::Rejected);
        };
        let expected = request_mac(
            &request_key(&signature),
            &MacFields {
                operation,
                method,
                path,
                query: request.query.unwrap_or_default(),
                body: request.body,
                nonce: &nonce,
                payload: &payload,
            },
        )?;
        let matches = expected.len() == presented.len()
            && openssl::memcmp::eq(expected.as_bytes(), presented.as_bytes());
        if !matches || !self.consume(&nonce, &payload) {
            return Ok(SignedVerdict::Rejected);
        }
        Ok(if live(claims.clone()).await {
            SignedVerdict::Admitted(claims)
        } else {
            SignedVerdict::RunInactive
        })
    }
}

/// A header as Starlette reads it: its first value, decoded as latin-1, or empty when absent.
fn header(headers: &HeaderMap, name: &str) -> String {
    headers.get(name).map_or_else(String::new, |value| {
        value.as_bytes().iter().copied().map(char::from).collect()
    })
}

/// Every field a relay could change.
pub struct MacFields<'a> {
    pub operation: &'a str,
    pub method: &'a Method,
    pub path: &'a str,
    /// The raw query string.
    pub query: &'a str,
    pub body: &'a [u8],
    pub nonce: &'a str,
    pub payload: &'a str,
}

/// Python's `derive_signed_request_key`. A digest, because the public challenge answers
/// HMAC(signature, nonce) for any nonce a caller picks.
pub fn request_key(signature: &[u8]) -> [u8; 32] {
    sha256(&[LABEL.as_bytes(), signature].concat())
}

/// Python's `signed_request_mac`, as lowercase hex.
pub fn request_mac(key: &[u8], fields: &MacFields<'_>) -> Result<String, ErrorStack> {
    let mut query: Vec<(String, String)> = form_urlencoded::parse(fields.query.as_bytes())
        .into_owned()
        .collect();
    query.sort();
    let text = |value: &str| Json::Str(value.to_owned());
    let message = dumps(
        &Json::Array(vec![
            text(LABEL),
            text(fields.operation),
            text(fields.method.as_str()),
            text(fields.path),
            Json::Array(
                query
                    .iter()
                    .map(|(name, value)| Json::Array(vec![text(name), text(value)]))
                    .collect(),
            ),
            text(&hex(&sha256(fields.body))),
            text(fields.nonce),
            text(fields.payload),
        ]),
        COMPACT,
    )
    .expect("an array of strings always encodes");
    Ok(hex(&hmac_sha256(key, message.as_bytes())?))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The process's one store, Python's `signed_request_nonces`.
pub fn requests() -> &'static SignedRequests {
    static REQUESTS: OnceLock<SignedRequests> = OnceLock::new();
    REQUESTS.get_or_init(|| SignedRequests::new(Instant::now))
}

static NATIVE_OWNER: AtomicBool = AtomicBool::new(false);

/// Record whether this process issues and spends the nonces. The `runtime_signed` family sets it
/// once, at activation.
pub fn set_native_owner(native: bool) {
    NATIVE_OWNER.store(native, Ordering::Release);
}

/// Whether this process issues and spends the nonces. While it is false, Python does.
pub fn native_owner() -> bool {
    NATIVE_OWNER.load(Ordering::Acquire)
}

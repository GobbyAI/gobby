//! Native managed `POST /api/runtime/handshake/challenge` (rulings R19, R29).
//!
//! Mirrors the challenge route in `src/gobby/servers/routes/runtime_handshake.py`
//! (`ChallengeRequest`, `_challenge_kind`, `_challenge_claims`, `grant_error_response` and
//! the route at :146-178) and `challenge_proof` with `_recompute_capability_signature` in
//! `src/gobby/runtime_grants/handshake.py:70-103`. The front door's challenge surface answers
//! interactive proofs and unknown kinds and hands a managed challenge on; this handler keeps
//! Python's answers for every kind so a request routed here directly is answered as Python
//! answers it.

use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::header::{AUTHORIZATION, CACHE_CONTROL};
use axum::http::{HeaderMap, HeaderValue, Response, StatusCode};
use base64::Engine as _;
use base64::engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD};
use gobby_core::capability_signing_key::read_capability_signing_key;
use gobby_core::capability_token::AGENT_TOKEN_VERSION;
use gobby_core::json::{CANONICAL, Json, dumps};
use openssl::error::ErrorStack;
use openssl::hash::MessageDigest;
use openssl::pkey::PKey;
use openssl::sign::Signer;
use serde_json::json;

use crate::RuntimeState;
use crate::config::json_response;
use crate::grant::internal;

/// The kind a challenge names when it names none (`ChallengeRequest.kind`).
const INTERACTIVE: &str = "interactive";
const MANAGED: &str = "managed";

/// Members of a JSON object, in document order with repeated keys collapsed as
/// `json.loads` collapses them.
type Members = Vec<(String, Json)>;

/// Python's `ChallengeRequest` (`extra="forbid"`). The nonce length cap is not applied here.
struct ChallengeRequest {
    nonce: String,
    kind: String,
    claims: Option<Members>,
    caller: Option<ChallengeCaller>,
}

/// Python's `ChallengeCaller` (`extra="forbid"`).
struct ChallengeCaller {
    kind: String,
    claims: Option<Members>,
}

/// A `HandshakeRejection` as `grant_error_response` renders it.
struct Rejection {
    code: &'static str,
    message: String,
}

impl Rejection {
    fn claims(message: impl Into<String>) -> Self {
        Self {
            code: "claims_mismatch",
            message: message.into(),
        }
    }
}

pub(crate) async fn answer_managed(
    State(state): State<Arc<RuntimeState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response<Body> {
    // FastAPI validates the body before the route runs. Its refusal is the surface's answer
    // to the same body, so both layers agree.
    let Some(request) = parse(&body) else {
        return detail(StatusCode::BAD_REQUEST, "invalid challenge request");
    };
    if headers.contains_key(AUTHORIZATION) {
        return grant_error(&Rejection {
            code: "credential_before_proof",
            message: "no credential attaches before challenge proof".into(),
        });
    }
    let Some(nonce) = decode_nonce(&request.nonce) else {
        return detail(StatusCode::BAD_REQUEST, "invalid nonce");
    };
    let kind = request
        .caller
        .as_ref()
        .map_or(request.kind.as_str(), |caller| caller.kind.as_str());
    if kind == INTERACTIVE {
        return detail(StatusCode::BAD_REQUEST, "interactive_challenge_is_native");
    }
    // Only a managed challenge reads the key; the reader never creates the file.
    let key = if kind == MANAGED {
        match read_capability_signing_key(&state.home) {
            Ok(key) => Some(key),
            Err(_) => return detail(StatusCode::SERVICE_UNAVAILABLE, "signing_key_unavailable"),
        }
    } else {
        None
    };
    // Python builds the claims argument before `challenge_proof` checks the kind.
    let payload = match challenge_claims(&request) {
        Ok(payload) => payload,
        Err(rejection) => return proof_rejected(&rejection),
    };
    let (Some(key), Some(payload)) = (key, payload) else {
        let message = if kind == MANAGED {
            "managed challenge requires claims".to_owned()
        } else {
            format!("unknown challenge kind {kind}")
        };
        return proof_rejected(&Rejection::claims(message));
    };
    match proof(key.as_bytes(), &payload, &nonce) {
        Ok(proof) => {
            let mut response = json_response(StatusCode::OK, json!({"proof": proof}));
            response
                .headers_mut()
                .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
            response
        }
        Err(error) => internal(error),
    }
}

/// The body as Python's `ChallengeRequest` validates it, or `None` where FastAPI refuses it.
fn parse(body: &[u8]) -> Option<ChallengeRequest> {
    let Json::Object(members) = Json::parse(std::str::from_utf8(body).ok()?).ok()? else {
        return None;
    };
    let mut request = ChallengeRequest {
        nonce: String::new(),
        kind: INTERACTIVE.to_owned(),
        claims: None,
        caller: None,
    };
    let mut nonce = None;
    for (key, value) in members {
        match key.as_str() {
            "nonce" => nonce = Some(string(value)?),
            "kind" => request.kind = string(value)?,
            "claims" => request.claims = object_or_null(value)?,
            "caller" => {
                request.caller = match value {
                    Json::Null => None,
                    Json::Object(members) => Some(caller(members)?),
                    _ => return None,
                }
            }
            _ => return None,
        }
    }
    request.nonce = nonce?;
    Some(request)
}

fn caller(members: Members) -> Option<ChallengeCaller> {
    let mut caller = ChallengeCaller {
        kind: INTERACTIVE.to_owned(),
        claims: None,
    };
    for (key, value) in members {
        match key.as_str() {
            "kind" => caller.kind = string(value)?,
            "claims" => caller.claims = object_or_null(value)?,
            _ => return None,
        }
    }
    Some(caller)
}

fn string(value: Json) -> Option<String> {
    match value {
        Json::Str(text) => Some(text),
        _ => None,
    }
}

/// `dict[str, object] | None`: the outer `None` refuses the value.
fn object_or_null(value: Json) -> Option<Option<Members>> {
    match value {
        Json::Null => Some(None),
        Json::Object(members) => Some(Some(members)),
        _ => None,
    }
}

/// Python's `base64.urlsafe_b64decode(nonce + "=" * (-len(nonce) % 4))`, decoded as the
/// challenge surface decodes it.
fn decode_nonce(nonce: &str) -> Option<Vec<u8>> {
    URL_SAFE
        .decode(nonce)
        .or_else(|_| URL_SAFE_NO_PAD.decode(nonce))
        .ok()
}

/// `_challenge_claims` followed by `managed_token_signing_payload`: the payload object the
/// capability signature covers, or `None` when the request carries no claims.
fn challenge_claims(request: &ChallengeRequest) -> Result<Option<Json>, Rejection> {
    let raw = request
        .caller
        .as_ref()
        .and_then(|caller| caller.claims.as_ref())
        .or(request.claims.as_ref());
    let Some(raw) = raw else {
        return Ok(None);
    };
    let get = |key: &str| {
        raw.iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value)
    };
    let kind = match get("kind") {
        None | Some(Json::Null) => None,
        Some(Json::Str(kind)) if !kind.is_empty() => Some(kind.clone()),
        Some(_) => return Err(Rejection::claims("challenge claims invalid kind")),
    };
    let required_str = |key: &str| match get(key) {
        Some(Json::Str(value)) if !value.is_empty() => Ok(Json::Str(value.clone())),
        _ => Err(Rejection::claims(format!("challenge claims missing {key}"))),
    };
    // A JSON boolean is its own variant, so only an integer passes, as `_required_int` has it.
    let required_int = |key: &str| match get(key) {
        Some(Json::Int(digits)) => Ok(Json::Int(digits.clone())),
        _ => Err(Rejection::claims(format!("challenge claims missing {key}"))),
    };
    let session_id = required_str("session_id")?;
    let project_id = required_str("project_id")?;
    let machine_id = required_str("machine_id")?;
    let iat = required_int("iat")?;
    let exp = required_int("exp")?;
    let mut payload = vec![
        ("exp".to_owned(), exp),
        ("iat".to_owned(), iat),
        ("machine_id".to_owned(), machine_id),
        ("project_id".to_owned(), project_id),
        ("session_id".to_owned(), session_id),
    ];
    // Owner claims carry over only as strings; `kind` whenever it is set.
    for owner in ["agent_run_id", "managed_execution_id"] {
        if let Some(Json::Str(value)) = get(owner) {
            payload.push((owner.to_owned(), Json::Str(value.clone())));
        }
    }
    if let Some(kind) = kind {
        payload.push(("kind".to_owned(), Json::Str(kind)));
    }
    Ok(Some(Json::Object(payload)))
}

/// `challenge_proof`: HMAC-SHA256 of the nonce under the recomputed capability signature,
/// as lowercase hex. An error names the step that failed, never a key, nonce or claim.
fn proof(key: &[u8], payload: &Json, nonce: &[u8]) -> Result<String, &'static str> {
    let canonical = dumps(payload, CANONICAL).map_err(|_| "challenge payload encoding")?;
    let signed = format!(
        "{AGENT_TOKEN_VERSION}.{}",
        URL_SAFE_NO_PAD.encode(canonical.as_bytes())
    );
    let secret = hmac_sha256(key, signed.as_bytes()).map_err(|_| "capability signature")?;
    let digest = hmac_sha256(&secret, nonce).map_err(|_| "challenge proof")?;
    Ok(digest.iter().map(|byte| format!("{byte:02x}")).collect())
}

pub(crate) fn hmac_sha256(key: &[u8], message: &[u8]) -> Result<Vec<u8>, ErrorStack> {
    let key = PKey::hmac(key)?;
    let mut signer = Signer::new(MessageDigest::sha256(), &key)?;
    signer.update(message)?;
    signer.sign_to_vec()
}

/// A refusal raised inside Python's `challenge_proof` call, which it logs by code only.
fn proof_rejected(rejection: &Rejection) -> Response<Body> {
    tracing::warn!(target: "gobby.runtime", "handshake challenge rejected: {}", rejection.code);
    grant_error(rejection)
}

fn detail(status: StatusCode, detail: &str) -> Response<Body> {
    json_response(status, json!({"detail": detail}))
}

/// `grant_error_response`: 401 for `credential_before_proof`, otherwise 403 for every code
/// this route raises.
fn grant_error(rejection: &Rejection) -> Response<Body> {
    let status = if rejection.code == "credential_before_proof" {
        StatusCode::UNAUTHORIZED
    } else {
        StatusCode::FORBIDDEN
    };
    json_response(
        status,
        json!({"code": rejection.code, "error": rejection.code, "message": rejection.message}),
    )
}

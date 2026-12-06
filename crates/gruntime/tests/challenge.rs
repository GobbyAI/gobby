//! Native managed `POST /api/runtime/handshake/challenge` (rulings R19, R29): the runtime
//! family claims an unauthenticated challenge without an Authorization header and answers the
//! managed proof and its refusals in Python's order.
//!
//! The oracle is Python's route (`src/gobby/servers/routes/runtime_handshake.py:146-178`,
//! `_challenge_claims` at :74-96, `grant_error_response` at :130-139) and `challenge_proof`
//! (`src/gobby/runtime_grants/handshake.py:70-103`). The proof vector is Python-minted: each
//! case is an agent token from `agent_token_vectors.json`, which Python's
//! `tools/mint_agent_token_vectors.py` signed with the file's key, and the managed proof for its
//! claims is HMAC-SHA256 keyed by the token's own signature over the nonce, the identity
//! `tests/servers/routes/test_runtime_handshake.py:62-85` and :217-249 pin. No request here
//! reaches a database: the family's pool points at a closed port.

use std::path::Path;

use anyhow::{Context as _, Result, anyhow, ensure};
use axum::body::Body;
use axum::http::header::{AUTHORIZATION, CACHE_CONTROL};
use axum::http::{Method, Request, StatusCode};
use base64::Engine as _;
use base64::engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD};
use gobby_core::admission::Admission;
use gobby_runtime::RuntimeFamily;
use openssl::hash::MessageDigest;
use openssl::pkey::PKey;
use openssl::sign::Signer;
use serde_json::{Value, json};
use uuid::Uuid;

use super::common::{call, claims, daemon_home, family, json_body};

const CHALLENGE_PATH: &str = "/api/runtime/handshake/challenge";

/// The Python-minted agent token vectors (generator and command in the file's `generated_by`).
const AGENT_TOKEN_VECTORS: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../gcore/tests/fixtures/agent_token_vectors.json"
));

/// The two Python-minted managed tokens: an agent_run seat and a tool_chat execution.
pub(super) const MANAGED_CASES: [&str; 2] = [
    "minted_agent_run_token_timed_verifies",
    "minted_tool_chat_token_verifies",
];

/// The nonce REC-PILOT recorded for the managed challenge (a1_runtime_challenge_managed_ok).
pub(super) const NONCE: &str = "c3ludGhldGljLW5vbmNl";

/// A pool that never connects: the challenge reads no database.
const UNREACHABLE_HUB: &str = "postgresql://test@127.0.0.1:1/test";

/// One Python-minted managed token: the claims its payload carries and the proof Python
/// answers for them.
pub(super) struct Vector {
    pub(super) claims: Value,
    pub(super) proof: String,
}

fn vectors_document() -> Result<Value> {
    Ok(serde_json::from_str(AGENT_TOKEN_VECTORS)?)
}

pub(super) fn signing_key() -> Result<[u8; 32]> {
    let hex = vectors_document()?["signing_key_hex"]
        .as_str()
        .ok_or_else(|| anyhow!("the vectors name their signing key"))?
        .to_owned();
    let bytes = (0..hex.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&hex[at..at + 2], 16))
        .collect::<Result<Vec<u8>, _>>()?;
    bytes
        .try_into()
        .map_err(|_| anyhow!("the vector signing key is 32 bytes"))
}

/// Python's `urlsafe_b64decode(text + "=" * (-len(text) % 4))`.
fn urlsafe(text: &str) -> Result<Vec<u8>> {
    URL_SAFE
        .decode(text)
        .or_else(|_| URL_SAFE_NO_PAD.decode(text))
        .with_context(|| "a urlsafe base64 segment")
}

fn hmac_hex(key: &[u8], message: &[u8]) -> Result<String> {
    let key = PKey::hmac(key)?;
    let mut signer = Signer::new(MessageDigest::sha256(), &key)?;
    signer.update(message)?;
    Ok(signer
        .sign_to_vec()?
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

pub(super) fn vector(name: &str) -> Result<Vector> {
    let document = vectors_document()?;
    let case = document["cases"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|case| case["name"] == name)
        .ok_or_else(|| anyhow!("no agent token vector named {name}"))?;
    ensure!(
        case["key"] == "signing",
        "{name} is signed with the vector key"
    );
    let token = case["token"]
        .as_str()
        .ok_or_else(|| anyhow!("{name} carries a token"))?;
    let mut segments = token.split('.');
    let (Some(_version), Some(payload), Some(signature), None) = (
        segments.next(),
        segments.next(),
        segments.next(),
        segments.next(),
    ) else {
        return Err(anyhow!("{name} is a three-part token"));
    };
    let claims: Value = serde_json::from_slice(&urlsafe(payload)?)?;
    let proof = hmac_hex(&urlsafe(signature)?, &urlsafe(NONCE)?)?;
    Ok(Vector { claims, proof })
}

/// A Gobby home with the machine identity, a bootstrap and `key` as the capability signing key
/// file: a regular file of mode 0600 owned by this process.
pub(super) fn home_with_key(key: &[u8]) -> Result<tempfile::TempDir> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;

    let home = daemon_home(Uuid::new_v4(), UNREACHABLE_HUB)?;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(home.path().join("capability_signing_key"))?;
    file.write_all(key)?;
    Ok(home)
}

pub(super) fn runtime(home: &Path) -> Result<RuntimeFamily> {
    family(UNREACHABLE_HUB, home)
}

/// The public challenge as the front door hands it on: no credential, so `Unauthenticated`.
pub(super) fn challenge(body: &Value, authorization: Option<&str>) -> Request<Body> {
    let mut builder = Request::builder()
        .method(Method::POST)
        .uri(CHALLENGE_PATH)
        .header("content-type", "application/json")
        .extension(Admission::Unauthenticated);
    if let Some(value) = authorization {
        builder = builder.header(AUTHORIZATION, value);
    }
    builder
        .body(Body::from(body.to_string()))
        .expect("static challenge request is valid")
}

fn claimed(family: &RuntimeFamily, request: &Request<Body>) -> bool {
    let (parts, ()) = Request::builder()
        .method(request.method().clone())
        .uri(request.uri().clone())
        .body(())
        .expect("a parts copy")
        .into_parts();
    let mut parts = parts;
    parts.headers = request.headers().clone();
    parts.extensions.insert(Admission::Unauthenticated);
    claims(family, &parts)
}

/// Python's `grant_error_response` body for a challenge rejection.
pub(super) fn rejection(code: &str, message: &str) -> Value {
    json!({"code": code, "error": code, "message": message})
}

#[tokio::test]
async fn managed_proof_matches_python_vector() -> Result<()> {
    let home = home_with_key(&signing_key()?)?;
    let family = runtime(home.path())?;
    for name in MANAGED_CASES {
        let vector = vector(name)?;
        // Python reads the claims from `claims`, or from `caller.claims` when a caller is sent
        // (runtime_handshake.py:54-57, :74-78); both forms prove the same claims.
        for body in [
            json!({"nonce": NONCE, "kind": "managed", "claims": vector.claims}),
            json!({"nonce": NONCE, "caller": {"kind": "managed", "claims": vector.claims}}),
        ] {
            let request = challenge(&body, None);
            let owned = claimed(&family, &request);
            let response = call(&family, request).await;
            let status = response.status();
            let cache = response
                .headers()
                .get(CACHE_CONTROL)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            let answer = json_body(response).await;
            assert_eq!(
                (status, answer, cache.as_deref()),
                (
                    StatusCode::OK,
                    json!({"proof": vector.proof}),
                    Some("no-store")
                ),
                "{name}: the family answers Python's managed proof"
            );
            assert!(
                owned,
                "{name}: the family claims an unauthenticated managed challenge"
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn managed_refusal_order() -> Result<()> {
    let key = signing_key()?;
    let good = home_with_key(&key)?;
    // Python answers 503 for a key file it cannot read (test_runtime_handshake.py:91-94).
    let damaged = home_with_key(b"damaged")?;
    let good_family = runtime(good.path())?;
    let damaged_family = runtime(damaged.path())?;
    let claims = vector(MANAGED_CASES[0])?.claims;
    let without = |field: &str| {
        let mut claims = claims.clone();
        claims
            .as_object_mut()
            .expect("vector claims are an object")
            .remove(field);
        claims
    };
    let with = |field: &str, value: Value| {
        let mut claims = claims.clone();
        claims[field] = value;
        claims
    };
    let managed =
        |nonce: &str, claims: Value| json!({"nonce": nonce, "kind": "managed", "claims": claims});

    // Step 1, an Authorization header, is the surface's answer (401 credential_before_proof,
    // runtime_handshake.py:148-154): the family never claims such a request, whatever else is
    // wrong with it.
    let with_authorization = challenge(&managed("A", without("session_id")), Some("Bearer x"));
    assert!(
        !claimed(&damaged_family, &with_authorization),
        "a challenge carrying Authorization stays the surface's"
    );
    assert!(
        claimed(
            &damaged_family,
            &challenge(&managed("A", without("session_id")), None)
        ),
        "the family claims the same challenge without Authorization"
    );

    let cases: Vec<(&str, &RuntimeFamily, Value, StatusCode, Value)> = vec![
        // Step 2: the nonce decodes before the key is read (runtime_handshake.py:155-158).
        (
            "invalid nonce before an unreadable key",
            &damaged_family,
            managed("A", without("session_id")),
            StatusCode::BAD_REQUEST,
            json!({"detail": "invalid nonce"}),
        ),
        // Step 3: the key is read before the claims (runtime_handshake.py:162-164).
        (
            "unreadable key before malformed claims",
            &damaged_family,
            managed(NONCE, without("session_id")),
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"detail": "signing_key_unavailable"}),
        ),
        (
            "unreadable key before missing claims",
            &damaged_family,
            json!({"nonce": NONCE, "kind": "managed"}),
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"detail": "signing_key_unavailable"}),
        ),
        // Step 4: `_challenge_claims`, then `challenge_proof` (runtime_handshake.py:74-96,
        // handshake.py:79-80).
        (
            "missing claims",
            &good_family,
            json!({"nonce": NONCE, "kind": "managed"}),
            StatusCode::FORBIDDEN,
            rejection("claims_mismatch", "managed challenge requires claims"),
        ),
        (
            "invalid kind before a missing field",
            &good_family,
            managed(NONCE, {
                let mut claims = with("kind", json!(""));
                claims
                    .as_object_mut()
                    .expect("vector claims are an object")
                    .remove("session_id");
                claims
            }),
            StatusCode::FORBIDDEN,
            rejection("claims_mismatch", "challenge claims invalid kind"),
        ),
        (
            "non-string kind",
            &good_family,
            managed(NONCE, with("kind", json!(7))),
            StatusCode::FORBIDDEN,
            rejection("claims_mismatch", "challenge claims invalid kind"),
        ),
        (
            "session_id is read first",
            &good_family,
            managed(NONCE, {
                let mut claims = without("session_id");
                claims
                    .as_object_mut()
                    .expect("vector claims are an object")
                    .remove("project_id");
                claims
            }),
            StatusCode::FORBIDDEN,
            rejection("claims_mismatch", "challenge claims missing session_id"),
        ),
        (
            "empty session_id",
            &good_family,
            managed(NONCE, with("session_id", json!(""))),
            StatusCode::FORBIDDEN,
            rejection("claims_mismatch", "challenge claims missing session_id"),
        ),
        (
            "project_id after session_id",
            &good_family,
            managed(NONCE, {
                let mut claims = without("project_id");
                claims
                    .as_object_mut()
                    .expect("vector claims are an object")
                    .remove("machine_id");
                claims
            }),
            StatusCode::FORBIDDEN,
            rejection("claims_mismatch", "challenge claims missing project_id"),
        ),
        (
            "machine_id after project_id",
            &good_family,
            managed(NONCE, with("machine_id", json!(1))),
            StatusCode::FORBIDDEN,
            rejection("claims_mismatch", "challenge claims missing machine_id"),
        ),
        (
            "a boolean iat is not an integer",
            &good_family,
            managed(NONCE, with("iat", json!(true))),
            StatusCode::FORBIDDEN,
            rejection("claims_mismatch", "challenge claims missing iat"),
        ),
        (
            "a string exp is not an integer",
            &good_family,
            managed(NONCE, with("exp", json!("4102444800"))),
            StatusCode::FORBIDDEN,
            rejection("claims_mismatch", "challenge claims missing exp"),
        ),
        // `caller.claims` wins over `claims` (runtime_handshake.py:75-76).
        (
            "caller claims replace body claims",
            &good_family,
            json!({
                "nonce": NONCE,
                "kind": "managed",
                "claims": claims.clone(),
                "caller": {"kind": "managed", "claims": without("session_id")},
            }),
            StatusCode::FORBIDDEN,
            rejection("claims_mismatch", "challenge claims missing session_id"),
        ),
    ];
    for (label, family, body, status, expected) in cases {
        let response = call(family, challenge(&body, None)).await;
        let answered = response.status();
        let answer = json_body(response).await;
        assert_eq!(
            (answered, answer),
            (status, expected),
            "{label}: the family refuses in Python's order"
        );
    }
    Ok(())
}

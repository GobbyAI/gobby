//! The verifier against tokens Python minted and classified under a fixed key and clock.
//!
//! `tests/fixtures/agent_token_vectors.json` holds each token, the key it is checked
//! under (`signing`, `other` or `absent`), the clock, and what Python's
//! `classify_agent_api_token` and `verify_expired_agent_api_token` returned.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;

use serde_json::Value;

use super::*;
use crate::capability_signing_key::{
    CAPABILITY_SIGNING_KEY_FILENAME, CapabilitySigningKey, read_capability_signing_key,
};
use gobby_test_support::credentials::{AgentTokenClaims, mint_agent_token};

const VECTORS: &str = include_str!("../../tests/fixtures/agent_token_vectors.json");

fn vectors() -> Value {
    serde_json::from_str(VECTORS).expect("the vectors file is JSON")
}

fn cases(vectors: &Value) -> &[Value] {
    vectors["cases"].as_array().expect("cases is an array")
}

fn hex_bytes(hex: &str) -> Vec<u8> {
    (0..hex.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(&hex[index..index + 2], 16).expect("hex key"))
        .collect()
}

/// The two keys of the vectors file, read through the real key reader.
struct Keys {
    _homes: [tempfile::TempDir; 2],
    signing: CapabilitySigningKey,
    other: CapabilitySigningKey,
    signing_bytes: Vec<u8>,
}

fn read_key(bytes: &[u8]) -> (tempfile::TempDir, CapabilitySigningKey) {
    let home = tempfile::tempdir().expect("temporary gobby home");
    let path = home.path().join(CAPABILITY_SIGNING_KEY_FILENAME);
    fs::write(&path, bytes).expect("write key file");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).expect("set key mode");
    let key = read_capability_signing_key(home.path()).expect("the vector key reads");
    (home, key)
}

fn keys(vectors: &Value) -> Keys {
    let signing_bytes = hex_bytes(vectors["signing_key_hex"].as_str().expect("signing key"));
    let (signing_home, signing) = read_key(&signing_bytes);
    let (other_home, other) = read_key(&hex_bytes(
        vectors["other_key_hex"].as_str().expect("other key"),
    ));
    Keys {
        _homes: [signing_home, other_home],
        signing,
        other,
        signing_bytes,
    }
}

fn key_for<'a>(keys: &'a Keys, case: &Value) -> Option<&'a CapabilitySigningKey> {
    match case["key"].as_str().expect("case key") {
        "signing" => Some(&keys.signing),
        "other" => Some(&keys.other),
        "absent" => None,
        unknown => panic!("unknown key mode {unknown}"),
    }
}

fn optional(value: &Value) -> Option<String> {
    value.as_str().map(str::to_owned)
}

fn expected_claims(claims: &Value) -> TokenClaims {
    TokenClaims {
        session_id: claims["session_id"]
            .as_str()
            .expect("session_id")
            .to_owned(),
        project_id: claims["project_id"]
            .as_str()
            .expect("project_id")
            .to_owned(),
        machine_id: claims["machine_id"]
            .as_str()
            .expect("machine_id")
            .to_owned(),
        iat: claims["iat"].as_i64().expect("iat"),
        exp: claims["exp"].as_i64().expect("exp"),
        agent_run_id: optional(&claims["agent_run_id"]),
        managed_execution_id: optional(&claims["managed_execution_id"]),
        kind: optional(&claims["kind"]),
    }
}

fn refusal_from(code: &str) -> TokenRefusal {
    match code {
        "invalid_token" => TokenRefusal::InvalidToken,
        "signing_key_unavailable" => TokenRefusal::SigningKeyUnavailable,
        "capability_invalid" => TokenRefusal::CapabilityInvalid,
        "capability_expired" => TokenRefusal::CapabilityExpired,
        unknown => panic!("unknown refusal code {unknown}"),
    }
}

fn expected_outcome(case: &Value) -> Result<TokenClaims, TokenRefusal> {
    let classify = &case["classify"];
    match classify.get("refusal") {
        Some(code) => Err(refusal_from(code.as_str().expect("refusal code"))),
        None => Ok(expected_claims(&classify["claims"])),
    }
}

fn classify_case(keys: &Keys, case: &Value) -> Result<TokenClaims, TokenRefusal> {
    classify_agent_token(
        case["token"].as_str().expect("token"),
        key_for(keys, case),
        case["now"].as_i64().expect("now"),
    )
}

/// Names of the cases whose native outcome differs from Python's, with both outcomes.
fn classify_mismatches(keys: &Keys, cases: &[&Value]) -> Vec<String> {
    cases
        .iter()
        .filter_map(|case| {
            let expected = expected_outcome(case);
            let actual = classify_case(keys, case);
            (actual != expected).then(|| {
                format!(
                    "{}: expected {expected:?}, got {actual:?}",
                    case["name"].as_str().unwrap_or("?")
                )
            })
        })
        .collect()
}

#[test]
fn refusal_codes_keep_python_spelling() {
    let codes: Vec<&str> = [
        TokenRefusal::InvalidToken,
        TokenRefusal::SigningKeyUnavailable,
        TokenRefusal::CapabilityInvalid,
        TokenRefusal::CapabilityExpired,
    ]
    .into_iter()
    .map(TokenRefusal::code)
    .collect();
    assert_eq!(
        codes,
        [
            "invalid_token",
            "signing_key_unavailable",
            "capability_invalid",
            "capability_expired"
        ],
        "each refusal reports Python's wire code"
    );
}

#[test]
fn python_admitted_vectors_verify_to_their_claims() {
    let vectors = vectors();
    let keys = keys(&vectors);
    let admitted: Vec<&Value> = cases(&vectors)
        .iter()
        .filter(|case| case["classify"].get("claims").is_some())
        .collect();
    let kinds: Vec<Option<String>> = admitted
        .iter()
        .map(|case| optional(&case["classify"]["claims"]["kind"]))
        .collect();
    for kind in ["session", "agent_run", "tool_chat", "maintenance", "custom"] {
        assert!(
            kinds.contains(&Some(kind.to_owned())),
            "the vectors admit a {kind} token"
        );
    }
    assert!(
        kinds.contains(&None),
        "the vectors admit a token with no kind"
    );
    let mismatches = classify_mismatches(&keys, &admitted);
    assert!(
        mismatches.is_empty(),
        "{} of {} admitted vectors differ from Python:\n{}",
        mismatches.len(),
        admitted.len(),
        mismatches.join("\n")
    );
}

#[test]
fn python_refused_vectors_are_refused_with_the_same_code_in_the_same_order() {
    let vectors = vectors();
    let keys = keys(&vectors);
    let refused: Vec<&Value> = cases(&vectors)
        .iter()
        .filter(|case| case["classify"].get("refusal").is_some())
        .collect();
    for code in [
        "invalid_token",
        "signing_key_unavailable",
        "capability_invalid",
        "capability_expired",
    ] {
        assert!(
            refused
                .iter()
                .any(|case| case["classify"]["refusal"].as_str() == Some(code)),
            "the vectors refuse a token with {code}"
        );
    }
    let mismatches = classify_mismatches(&keys, &refused);
    assert!(
        mismatches.is_empty(),
        "{} of {} refused vectors differ from Python:\n{}",
        mismatches.len(),
        refused.len(),
        mismatches.join("\n")
    );
}

#[test]
fn expired_claims_are_read_only_where_python_reads_them() {
    let vectors = vectors();
    let keys = keys(&vectors);
    let mismatches: Vec<String> = cases(&vectors)
        .iter()
        .filter_map(|case| {
            let expected = match &case["verify_expired"] {
                Value::Null => None,
                claims => Some(expected_claims(claims)),
            };
            let actual = verify_expired_agent_token(
                case["token"].as_str().expect("token"),
                key_for(&keys, case),
                case["now"].as_i64().expect("now"),
            );
            (actual != expected).then(|| {
                format!(
                    "{}: expected {expected:?}, got {actual:?}",
                    case["name"].as_str().unwrap_or("?")
                )
            })
        })
        .collect();
    assert!(
        mismatches.is_empty(),
        "{} vectors read expired claims unlike Python:\n{}",
        mismatches.len(),
        mismatches.join("\n")
    );
}

/// Vectors whose token is Python's canonical minted form, so a Rust mint of the same
/// claims must reproduce it byte for byte.
const CANONICAL_CASES: &[&str] = &[
    "minted_session_token_verifies",
    "minted_session_token_default_ttl_verifies",
    "minted_agent_run_token_timed_verifies",
    "minted_agent_run_token_untimed_verifies",
    "minted_tool_chat_token_verifies",
    "minted_maintenance_token_before_expiry_verifies",
    "session_kind_without_owner_verifies",
    "absent_kind_with_run_owner_verifies",
    "custom_kind_with_execution_owner_verifies",
    "payload_escaped_unicode_session_id",
    "payload_escaped_del_session_id",
];

#[test]
fn rust_minted_tokens_match_python_bytes_and_verify() {
    let vectors = vectors();
    let keys = keys(&vectors);
    let mut minted_tokens = Vec::with_capacity(CANONICAL_CASES.len());
    for name in CANONICAL_CASES {
        let case = cases(&vectors)
            .iter()
            .find(|case| case["name"].as_str() == Some(name))
            .unwrap_or_else(|| panic!("the vectors hold {name}"));
        let claims = expected_claims(&case["classify"]["claims"]);
        let minted = mint_agent_token(
            &keys.signing_bytes,
            &AgentTokenClaims {
                session_id: &claims.session_id,
                project_id: &claims.project_id,
                machine_id: &claims.machine_id,
                iat: claims.iat,
                exp: claims.exp,
                agent_run_id: claims.agent_run_id.as_deref(),
                managed_execution_id: claims.managed_execution_id.as_deref(),
                kind: claims.kind.as_deref(),
            },
        );
        assert_eq!(
            minted,
            case["token"].as_str().expect("token"),
            "{name}: the Rust mint reproduces Python's token"
        );
        minted_tokens.push((name, minted, claims));
    }
    for (name, minted, claims) in minted_tokens {
        assert_eq!(
            classify_agent_token(&minted, Some(&keys.signing), claims.iat),
            Ok(claims),
            "{name}: the Rust-minted token verifies to its claims"
        );
    }
}

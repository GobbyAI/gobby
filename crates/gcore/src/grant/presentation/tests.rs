use std::path::PathBuf;

use serde_json::json;

use super::*;
use crate::grant::{EXPECTED_API_CONTRACT, GRANT_VERSION, expected_schema_identity};

const SECRET: &[u8] = b"presentation-test-secret";
/// Checksum and signature Python's `sign_grant` produces for the golden grant.
const PYTHON_CHECKSUM: &str = "a57b3c09543433cb87253ffb80eb7c4a5bfb6dc26b660108e943c37e6bc88d13";
const PYTHON_SIGNATURE: &str = "ee4a2c66b696005c7b56df41e20fda506d90b956e96ab4e560d0e16df84b72fc";
const TOKEN: &str = "cafebabedeadbeef";
const EPOCH: i64 = 7;
const NOW: i64 = 1_700_000_100;

fn golden() -> GrantBundle {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/runtime_grants/golden/direct_datastores.json");
    let raw = std::fs::read(path).expect("golden grant");
    serde_json::from_slice(raw.trim_ascii()).expect("parse golden grant")
}

fn context() -> PresentationContext<'static> {
    PresentationContext {
        token: TOKEN,
        fencing_epoch: EPOCH,
        signing_secret: SECRET,
    }
}

/// The golden grant, edited to be presentable at `NOW`, left with a stale signature.
fn edited(edit: impl FnOnce(&mut GrantBundle)) -> GrantBundle {
    let mut grant = golden();
    grant.deployment.token = TOKEN.into();
    grant.deployment.fencing_epoch = EPOCH;
    grant.schema_identity = expected_schema_identity();
    grant.api_contract = EXPECTED_API_CONTRACT;
    grant.version = GRANT_VERSION;
    grant.expires_at = NOW + 3_500;
    edit(&mut grant);
    grant
}

/// The edited grant, signed the way the daemon signs, so only the edit can fail.
fn resigned(edit: impl FnOnce(&mut GrantBundle)) -> GrantBundle {
    sign_grant(&edited(edit), SECRET).expect("sign")
}

#[test]
fn signature_matches_python_vector() {
    let grant = golden();
    let signed = sign_grant(&grant, SECRET).expect("sign");

    assert_eq!(signed.payload_checksum, PYTHON_CHECKSUM);
    assert_eq!(signed.signature, PYTHON_SIGNATURE);
    assert!(signature_matches(&signed, SECRET));
    assert!(!signature_matches(&signed, b"wrong-secret"));
    assert!(
        !signature_matches(&grant, SECRET),
        "the golden file is signed with another secret"
    );
}

#[test]
fn rejection_matrix_maps_codes_to_statuses() {
    let matrix = [
        (Rejection::InvalidSignature, "invalid_signature", 403),
        (Rejection::WrongDeployment, "wrong_deployment", 403),
        (Rejection::WrongSchema, "wrong_schema", 403),
        (Rejection::WrongApiContract, "wrong_api_contract", 403),
        (Rejection::StaleEpoch, "stale_epoch", 409),
        (Rejection::Expired, "expired", 401),
        (Rejection::Revoked, "revoked", 403),
        (Rejection::WrongCapability, "wrong_capability", 403),
        (Rejection::ClaimsMismatch, "claims_mismatch", 403),
        (
            Rejection::CredentialIssuanceFailed,
            "credential_issuance_failed",
            403,
        ),
        (
            Rejection::CredentialBeforeProof,
            "credential_before_proof",
            401,
        ),
    ];
    for (rejection, code, status) in matrix {
        assert_eq!(rejection.code(), code);
        assert_eq!(rejection.status(), status, "{code}");
        assert!(!rejection.message().is_empty(), "{code}");
        assert_eq!(
            rejection.body(),
            json!({"code": code, "error": code, "message": rejection.message()}),
            "{code}"
        );
    }
}

#[test]
fn checks_run_in_python_order() {
    let context = context();
    assert_eq!(verify_static(&resigned(|_| {}), &context, NOW), Ok(()));

    let cases = [
        (
            "zeroed signature",
            edited(|grant| grant.signature = "00".repeat(32)),
            "invalid_signature",
        ),
        (
            "zeroed checksum with a stale signature",
            edited(|grant| grant.payload_checksum = "00".repeat(32)),
            "invalid_signature",
        ),
        (
            "signature before deployment",
            edited(|grant| {
                grant.deployment.token = "other-deployment".into();
                grant.signature = "00".repeat(32);
            }),
            "invalid_signature",
        ),
        (
            "deployment before schema",
            resigned(|grant| {
                grant.deployment.token = "other-deployment".into();
                grant.schema_identity.latest_version += 1;
            }),
            "wrong_deployment",
        ),
        (
            "schema before contract",
            resigned(|grant| {
                grant.schema_identity.latest_version += 1;
                grant.api_contract = 2;
            }),
            "wrong_schema",
        ),
        (
            "contract before epoch",
            resigned(|grant| {
                grant.api_contract = 2;
                grant.deployment.fencing_epoch = EPOCH - 1;
            }),
            "wrong_api_contract",
        ),
        (
            "grant version counts as contract",
            resigned(|grant| grant.version = GRANT_VERSION - 1),
            "wrong_api_contract",
        ),
        (
            "epoch before expiry",
            resigned(|grant| {
                grant.deployment.fencing_epoch = EPOCH - 1;
                grant.expires_at = NOW;
            }),
            "stale_epoch",
        ),
        (
            "expiry",
            resigned(|grant| grant.expires_at = NOW),
            "expired",
        ),
    ];
    for (name, grant, code) in cases {
        let rejection = verify_static(&grant, &context, NOW).expect_err(name);
        assert_eq!(rejection.code(), code, "{name}");
    }
}

fn header_for(value: &serde_json::Value) -> String {
    openssl::base64::encode_block(value.to_string().as_bytes())
        .replace('+', "-")
        .replace('/', "_")
        .trim_end_matches('=')
        .to_string()
}

#[test]
fn header_carrying_image_extraction_capability_is_malformed() {
    let mut wire = serde_json::to_value(resigned(|_| {})).expect("json");
    assert!(
        decode_grant_header(&header_for(&wire)).is_ok(),
        "the raw header encoding decodes a presentable grant"
    );
    wire["capabilities"]
        .as_object_mut()
        .expect("capabilities")
        .insert("vision_extract".into(), json!({"mode": "daemon"}));
    match decode_grant_header(&header_for(&wire)) {
        Err(GrantError::Malformed(detail)) => assert!(
            detail.contains("vision_extract"),
            "the refusal must name the refused capability: {detail}"
        ),
        other => panic!("expected Malformed, got {other:?}"),
    }
}

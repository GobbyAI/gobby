use serde_json::json;

use crate::config::{
    CapturedConfig, CapturedConfigRow, EffectiveValue, EffectiveValueError,
    classify_effective_values, secret_marker_prefix,
};

const DIM: &str = "ai.embeddings.dim";
const MODEL: &str = "ai.embeddings.model";

fn row(key: &str, value: &str, revision: i64) -> CapturedConfigRow {
    CapturedConfigRow {
        key: key.to_string(),
        value: value.to_string(),
        is_secret: false,
        revision,
    }
}

fn capture(rows: Vec<CapturedConfigRow>) -> CapturedConfig {
    CapturedConfig { revision: 7, rows }
}

fn classify_one(rows: Vec<CapturedConfigRow>, key: &str) -> EffectiveValue {
    let mut values =
        classify_effective_values(&capture(rows), 7, &[key]).expect("a coherent capture");
    values.remove(key).expect("every requested key is answered")
}

#[test]
fn absent_keys_take_the_declared_default() {
    let values =
        classify_effective_values(&capture(Vec::new()), 7, &[DIM, MODEL]).expect("coherent");
    assert_eq!(values.len(), 2);
    assert_eq!(values[DIM], EffectiveValue::Default(json!(1024)));
    assert_eq!(
        values[MODEL],
        EffectiveValue::Default(json!("qwen3-embedding:0.6b-q8_0"))
    );
}

#[test]
fn a_declared_null_default_is_a_default() {
    assert_eq!(
        classify_one(Vec::new(), "ai.embeddings.query_prefix"),
        EffectiveValue::Default(json!(null))
    );
}

#[test]
fn a_stored_value_is_an_override_at_its_row_revision() {
    for (key, stored, value) in [
        (DIM, "768", json!(768)),
        // A stored value equal to the default is still an override.
        (DIM, "1024", json!(1024)),
        ("ai.embeddings.query_prefix", "null", json!(null)),
    ] {
        assert_eq!(
            classify_one(vec![row(key, stored, 6)], key),
            EffectiveValue::Override { value, revision: 6 },
            "{key} = {stored}"
        );
    }
}

#[test]
fn a_secret_marked_row_is_unavailable_even_when_it_equals_the_default() {
    let mut secret = row(MODEL, "\"qwen3-embedding:0.6b-q8_0\"", 6);
    secret.is_secret = true;
    assert_eq!(
        classify_one(vec![secret], MODEL),
        EffectiveValue::Unavailable
    );
}

#[test]
fn a_secret_row_with_a_wrong_flag_or_an_embedded_marker_is_unavailable() {
    let marker = format!("\"{}name\"", secret_marker_prefix());
    let escaped = marker.replace('$', "\\u0024");
    for (key, stored) in [
        ("ai.embeddings.api_key", &marker),
        (MODEL, &marker),
        (MODEL, &escaped),
    ] {
        assert_eq!(
            classify_one(vec![row(key, stored, 6)], key),
            EffectiveValue::Unavailable,
            "{key} = {stored}"
        );
    }
}

#[test]
fn keys_without_a_declared_value_are_unavailable() {
    for key in [
        "unknown.key",
        // Registered, with no default in the contract.
        "ai.embeddings.timeout_seconds",
        // A pattern's default is the whole map, so one absent entry has none.
        "context_window_overrides.some-model",
    ] {
        assert_eq!(
            classify_one(Vec::new(), key),
            EffectiveValue::Unavailable,
            "{key}"
        );
    }
    assert_eq!(
        classify_one(vec![row("unknown.key", "1", 6)], "unknown.key"),
        EffectiveValue::Unavailable
    );
}

#[test]
fn a_revision_mismatch_fails_closed_with_identical_keys() {
    let captured = CapturedConfig {
        revision: 8,
        rows: vec![row(DIM, "768", 6)],
    };
    assert_eq!(
        classify_effective_values(&captured, 7, &[DIM]),
        Err(EffectiveValueError::RevisionMismatch {
            expected: 7,
            captured: 8
        })
    );
}

#[test]
fn a_row_outside_the_captured_revision_fails_closed() {
    for revision in [-1, 8] {
        assert_eq!(
            // The torn row need not be a requested one.
            classify_effective_values(&capture(vec![row(MODEL, "\"m\"", revision)]), 7, &[DIM]),
            Err(EffectiveValueError::TornRow {
                key: MODEL.to_string(),
                revision,
                captured: 7
            })
        );
    }
}

#[test]
fn invalid_stored_json_fails_closed_without_quoting_the_value() {
    let error = classify_effective_values(&capture(vec![row(DIM, "{private", 6)]), 7, &[DIM])
        .expect_err("invalid JSON is refused");
    assert_eq!(
        error,
        EffectiveValueError::InvalidJson {
            key: DIM.to_string()
        }
    );
    assert!(!error.to_string().contains("private"));
}

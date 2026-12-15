//! `gobby_core::tool_results::config` against Python's `ToolResultOffloadConfig`.
//!
//! Defaults come from the embedded runtime configuration contract, which is generated from
//! the Python registry; this file parses the same asset itself, so a default copied by hand
//! into the resolver would not satisfy it. The bounds are Python's `Field(ge, le)` values and
//! the cross-field refusals are `validate_size_relationships`, checked in Python's order.
//! Every source value is a JSON-encoded `config_store` value.

use std::collections::{BTreeMap, BTreeSet};

use gobby_core::config::{ConfigSource, exact_key_default};
use gobby_core::tool_results::config::{
    KEY_PREFIX, MapConfigSource, OffloadConfig, OffloadConfigError, resolve,
};
use serde_json::Value;

const CONTRACT: &str = include_str!("../assets/config/runtime_config_contract.json");

/// The nine live `tool_result_offload` field names.
const FIELDS: [&str; 9] = [
    "enabled",
    "threshold_chars",
    "max_envelope_chars",
    "preview_chars",
    "chunk_chars",
    "max_stored_chars",
    "intent_match_limit",
    "retention_days",
    "exempt_tools",
];

fn full_key(field: &str) -> String {
    format!("{KEY_PREFIX}{field}")
}

/// The contract's `default` for `key`, read straight from the asset.
fn contract_default(key: &str) -> Value {
    let contract: Value = serde_json::from_str(CONTRACT).expect("runtime contract parses");
    let entries = contract["exactKeys"]
        .as_array()
        .expect("contract has exactKeys");
    entries
        .iter()
        .find(|entry| entry["key"] == key)
        .and_then(|entry| entry.get("default"))
        .cloned()
        .unwrap_or_else(|| panic!("contract has no default for {key}"))
}

fn contract_usize(field: &str) -> usize {
    let value = contract_default(&full_key(field));
    let number = value
        .as_u64()
        .unwrap_or_else(|| panic!("contract default for {field} is not an unsigned integer"));
    usize::try_from(number).expect("contract default fits usize")
}

/// The configuration an empty source resolves to, built from the contract asset.
fn contract_config() -> OffloadConfig {
    let exempt = contract_default(&full_key("exempt_tools"));
    OffloadConfig {
        enabled: contract_default(&full_key("enabled"))
            .as_bool()
            .expect("enabled default is a boolean"),
        threshold_chars: contract_usize("threshold_chars"),
        max_envelope_chars: contract_usize("max_envelope_chars"),
        preview_chars: contract_usize("preview_chars"),
        chunk_chars: contract_usize("chunk_chars"),
        max_stored_chars: contract_usize("max_stored_chars"),
        intent_match_limit: contract_usize("intent_match_limit"),
        retention_days: u32::try_from(contract_usize("retention_days"))
            .expect("retention default fits u32"),
        exempt_tools: exempt
            .as_array()
            .expect("exempt_tools default is an array")
            .iter()
            .map(|item| item.as_str().expect("exempt entry is a string").to_string())
            .collect(),
    }
}

/// A source holding `pairs`, each a field name and its JSON-encoded value.
fn source(pairs: &[(&str, &str)]) -> MapConfigSource {
    MapConfigSource::new(
        pairs
            .iter()
            .map(|(field, value)| (full_key(field), (*value).to_string()))
            .collect(),
    )
}

/// Field names and their JSON-encoded values.
type Pairs = Vec<(&'static str, &'static str)>;

/// What `resolve` answers.
type Outcome = Result<OffloadConfig, OffloadConfigError>;

fn resolve_pairs(pairs: &[(&str, &str)]) -> Outcome {
    resolve(&mut source(pairs))
}

fn out_of_bounds(field: &str, value: i64, min: i64, max: i64) -> OffloadConfigError {
    OffloadConfigError::OutOfBounds {
        key: full_key(field),
        value,
        min,
        max,
    }
}

/// Records every key read, answering from a JSON-encoded map.
struct RecordingSource {
    values: BTreeMap<String, String>,
    read: BTreeSet<String>,
}

impl ConfigSource for RecordingSource {
    fn config_value(&mut self, key: &str) -> Option<String> {
        self.read.insert(key.to_string());
        self.values.get(key).cloned()
    }

    fn resolve_value(&mut self, value: &str) -> anyhow::Result<String> {
        Ok(value.to_string())
    }
}

#[test]
fn exact_key_default_answers_each_offload_key_from_the_contract() {
    let actual: Vec<(String, Option<Value>)> = FIELDS
        .iter()
        .map(|field| {
            let key = full_key(field);
            let default = exact_key_default(&key).cloned();
            (key, default)
        })
        .chain([(
            "tool_result_offload.synthetic_absent".to_string(),
            exact_key_default("tool_result_offload.synthetic_absent").cloned(),
        )])
        .collect();
    let expected: Vec<(String, Option<Value>)> = FIELDS
        .iter()
        .map(|field| {
            let key = full_key(field);
            let default = contract_default(&key);
            (key, Some(default))
        })
        .chain([("tool_result_offload.synthetic_absent".to_string(), None)])
        .collect();
    assert_eq!(actual, expected);
}

#[test]
fn absent_keys_resolve_to_the_contract_defaults() {
    assert_eq!(resolve_pairs(&[]), Ok(contract_config()));
}

#[test]
fn present_keys_override_every_default() {
    let resolved = resolve_pairs(&[
        ("enabled", "false"),
        ("threshold_chars", "20000"),
        ("max_envelope_chars", "9000"),
        ("preview_chars", "3000"),
        ("chunk_chars", "1000"),
        ("max_stored_chars", "3000000"),
        ("intent_match_limit", "7"),
        ("retention_days", "30"),
        ("exempt_tools", r#"["synthetic-*","synthetic/echo"]"#),
    ]);
    let expected = OffloadConfig {
        enabled: false,
        threshold_chars: 20_000,
        max_envelope_chars: 9_000,
        preview_chars: 3_000,
        chunk_chars: 1_000,
        max_stored_chars: 3_000_000,
        intent_match_limit: 7,
        retention_days: 30,
        exempt_tools: vec!["synthetic-*".to_string(), "synthetic/echo".to_string()],
    };
    assert_eq!(resolved, Ok(expected));
}

#[test]
fn disabled_flag_resolves_disabled_with_contract_defaults_elsewhere() {
    let mut disabled = source(&[("enabled", "false")]);
    assert_eq!(
        disabled.config_value(&full_key("enabled")).as_deref(),
        Some("false")
    );
    let expected = OffloadConfig {
        enabled: false,
        ..contract_config()
    };
    assert_eq!(resolve(&mut disabled), Ok(expected));
}

#[test]
fn each_integer_bound_accepts_its_limits() {
    let defaults = contract_config();
    let cases: Vec<(&str, Pairs, OffloadConfig)> = vec![
        (
            "threshold_chars at le",
            vec![
                ("threshold_chars", "10000000"),
                ("max_stored_chars", "10000000"),
            ],
            OffloadConfig {
                threshold_chars: 10_000_000,
                max_stored_chars: 10_000_000,
                ..defaults.clone()
            },
        ),
        (
            "max_envelope_chars at ge",
            vec![("max_envelope_chars", "2000")],
            OffloadConfig {
                max_envelope_chars: 2_000,
                ..defaults.clone()
            },
        ),
        (
            "max_envelope_chars and preview_chars at le",
            vec![
                ("threshold_chars", "1000001"),
                ("max_envelope_chars", "1000000"),
                ("preview_chars", "1000000"),
            ],
            OffloadConfig {
                threshold_chars: 1_000_001,
                max_envelope_chars: 1_000_000,
                preview_chars: 1_000_000,
                ..defaults.clone()
            },
        ),
        (
            "preview_chars at ge",
            vec![("preview_chars", "0")],
            OffloadConfig {
                preview_chars: 0,
                ..defaults.clone()
            },
        ),
        (
            "chunk_chars at ge",
            vec![("chunk_chars", "200")],
            OffloadConfig {
                chunk_chars: 200,
                ..defaults.clone()
            },
        ),
        (
            "chunk_chars at le",
            vec![("chunk_chars", "100000")],
            OffloadConfig {
                chunk_chars: 100_000,
                ..defaults.clone()
            },
        ),
        (
            "max_stored_chars at ge",
            vec![("threshold_chars", "10000"), ("max_stored_chars", "10000")],
            OffloadConfig {
                threshold_chars: 10_000,
                max_stored_chars: 10_000,
                ..defaults.clone()
            },
        ),
        (
            "max_stored_chars at le",
            vec![("max_stored_chars", "100000000")],
            OffloadConfig {
                max_stored_chars: 100_000_000,
                ..defaults.clone()
            },
        ),
        (
            "intent_match_limit at ge",
            vec![("intent_match_limit", "0")],
            OffloadConfig {
                intent_match_limit: 0,
                ..defaults.clone()
            },
        ),
        (
            "intent_match_limit at le",
            vec![("intent_match_limit", "50")],
            OffloadConfig {
                intent_match_limit: 50,
                ..defaults.clone()
            },
        ),
        (
            "retention_days at ge",
            vec![("retention_days", "1")],
            OffloadConfig {
                retention_days: 1,
                ..defaults.clone()
            },
        ),
        (
            "retention_days at le",
            vec![("retention_days", "3650")],
            OffloadConfig {
                retention_days: 3_650,
                ..defaults.clone()
            },
        ),
    ];
    let actual: Vec<(&str, Outcome)> = cases
        .iter()
        .map(|(name, pairs, _)| (*name, resolve_pairs(pairs)))
        .collect();
    let expected: Vec<(&str, Outcome)> = cases
        .iter()
        .map(|(name, _, config)| (*name, Ok(config.clone())))
        .collect();
    assert_eq!(actual, expected);
}

#[test]
fn each_integer_bound_refuses_one_past_its_limits() {
    let cases: Vec<(Pairs, OffloadConfigError)> = vec![
        (
            vec![("threshold_chars", "999")],
            out_of_bounds("threshold_chars", 999, 1_000, 10_000_000),
        ),
        (
            vec![
                ("threshold_chars", "10000001"),
                ("max_stored_chars", "100000000"),
            ],
            out_of_bounds("threshold_chars", 10_000_001, 1_000, 10_000_000),
        ),
        (
            vec![("max_envelope_chars", "1999")],
            out_of_bounds("max_envelope_chars", 1_999, 2_000, 1_000_000),
        ),
        (
            vec![
                ("threshold_chars", "2000000"),
                ("max_envelope_chars", "1000001"),
            ],
            out_of_bounds("max_envelope_chars", 1_000_001, 2_000, 1_000_000),
        ),
        (
            vec![("preview_chars", "-1")],
            out_of_bounds("preview_chars", -1, 0, 1_000_000),
        ),
        (
            vec![("preview_chars", "1000001")],
            out_of_bounds("preview_chars", 1_000_001, 0, 1_000_000),
        ),
        (
            vec![("chunk_chars", "199")],
            out_of_bounds("chunk_chars", 199, 200, 100_000),
        ),
        (
            vec![("chunk_chars", "100001")],
            out_of_bounds("chunk_chars", 100_001, 200, 100_000),
        ),
        (
            vec![("max_stored_chars", "9999")],
            out_of_bounds("max_stored_chars", 9_999, 10_000, 100_000_000),
        ),
        (
            vec![("max_stored_chars", "100000001")],
            out_of_bounds("max_stored_chars", 100_000_001, 10_000, 100_000_000),
        ),
        (
            vec![("intent_match_limit", "-1")],
            out_of_bounds("intent_match_limit", -1, 0, 50),
        ),
        (
            vec![("intent_match_limit", "51")],
            out_of_bounds("intent_match_limit", 51, 0, 50),
        ),
        (
            vec![("retention_days", "0")],
            out_of_bounds("retention_days", 0, 1, 3_650),
        ),
        (
            vec![("retention_days", "3651")],
            out_of_bounds("retention_days", 3_651, 1, 3_650),
        ),
    ];
    let actual: Vec<Outcome> = cases
        .iter()
        .map(|(pairs, _)| resolve_pairs(pairs))
        .collect();
    let expected: Vec<Outcome> = cases.iter().map(|(_, error)| Err(error.clone())).collect();
    assert_eq!(actual, expected);
}

#[test]
fn cross_field_relationships_refuse_like_python() {
    let defaults = contract_config();
    let cases: Vec<(&str, Pairs, Outcome)> = vec![
        (
            "envelope equal to threshold is refused",
            vec![
                ("threshold_chars", "10000"),
                ("max_envelope_chars", "10000"),
            ],
            Err(OffloadConfigError::EnvelopeNotBelowThreshold {
                max_envelope_chars: 10_000,
                threshold_chars: 10_000,
            }),
        ),
        (
            "threshold at its ge bound cannot exceed the smallest envelope",
            vec![("threshold_chars", "1000"), ("max_envelope_chars", "2000")],
            Err(OffloadConfigError::EnvelopeNotBelowThreshold {
                max_envelope_chars: 2_000,
                threshold_chars: 1_000,
            }),
        ),
        (
            "envelope one below threshold is accepted",
            vec![("threshold_chars", "10000"), ("max_envelope_chars", "9999")],
            Ok(OffloadConfig {
                threshold_chars: 10_000,
                max_envelope_chars: 9_999,
                ..defaults.clone()
            }),
        ),
        (
            "preview one past envelope is refused",
            vec![("max_envelope_chars", "8000"), ("preview_chars", "8001")],
            Err(OffloadConfigError::PreviewExceedsEnvelope {
                preview_chars: 8_001,
                max_envelope_chars: 8_000,
            }),
        ),
        (
            "preview equal to envelope is accepted",
            vec![("max_envelope_chars", "8000"), ("preview_chars", "8000")],
            Ok(OffloadConfig {
                max_envelope_chars: 8_000,
                preview_chars: 8_000,
                ..defaults.clone()
            }),
        ),
        (
            "stored one below threshold is refused",
            vec![("threshold_chars", "15000"), ("max_stored_chars", "14999")],
            Err(OffloadConfigError::StoredBelowThreshold {
                max_stored_chars: 14_999,
                threshold_chars: 15_000,
            }),
        ),
        (
            "stored equal to threshold is accepted",
            vec![("threshold_chars", "15000"), ("max_stored_chars", "15000")],
            Ok(OffloadConfig {
                threshold_chars: 15_000,
                max_stored_chars: 15_000,
                ..defaults.clone()
            }),
        ),
        (
            "the envelope check runs before the stored check",
            vec![
                ("threshold_chars", "50000"),
                ("max_envelope_chars", "60000"),
                ("max_stored_chars", "20000"),
            ],
            Err(OffloadConfigError::EnvelopeNotBelowThreshold {
                max_envelope_chars: 60_000,
                threshold_chars: 50_000,
            }),
        ),
        (
            "the envelope check runs before the preview check",
            vec![
                ("threshold_chars", "15000"),
                ("max_envelope_chars", "20000"),
                ("preview_chars", "25000"),
            ],
            Err(OffloadConfigError::EnvelopeNotBelowThreshold {
                max_envelope_chars: 20_000,
                threshold_chars: 15_000,
            }),
        ),
    ];
    let actual: Vec<(&str, Outcome)> = cases
        .iter()
        .map(|(name, pairs, _)| (*name, resolve_pairs(pairs)))
        .collect();
    let expected: Vec<(&str, Outcome)> = cases
        .iter()
        .map(|(name, _, outcome)| (*name, outcome.clone()))
        .collect();
    assert_eq!(actual, expected);
}

#[test]
fn resolve_reads_exactly_the_nine_prefixed_keys() {
    let mut recording = RecordingSource {
        values: BTreeMap::from([
            (full_key("enabled"), "false".to_string()),
            (
                "tool_result_offload_synthetic.enabled".to_string(),
                "true".to_string(),
            ),
        ]),
        read: BTreeSet::new(),
    };
    let resolved = resolve(&mut recording);
    let expected_reads: BTreeSet<String> = FIELDS.iter().map(|field| full_key(field)).collect();
    assert_eq!(recording.read, expected_reads);
    assert_eq!(
        resolved,
        Ok(OffloadConfig {
            enabled: false,
            ..contract_config()
        })
    );
}

/// `tests/contracts/gw2/test_gw2_vectors.py` writes this file from Python's own validation of
/// each stored row (`json.loads`, then pydantic's lax `model_validate`), every other key at
/// its default.
const COERCION_FIXTURE: &str = include_str!("fixtures/gw2/config_coercion.json");

/// The resolved value of the field `key` names, as JSON.
fn resolved_field(config: &OffloadConfig, key: &str) -> Value {
    match key.strip_prefix(KEY_PREFIX) {
        Some("enabled") => Value::from(config.enabled),
        Some("threshold_chars") => Value::from(config.threshold_chars),
        Some("max_envelope_chars") => Value::from(config.max_envelope_chars),
        Some("preview_chars") => Value::from(config.preview_chars),
        Some("chunk_chars") => Value::from(config.chunk_chars),
        Some("max_stored_chars") => Value::from(config.max_stored_chars),
        Some("intent_match_limit") => Value::from(config.intent_match_limit),
        Some("retention_days") => Value::from(config.retention_days),
        Some("exempt_tools") => Value::from(config.exempt_tools.clone()),
        _ => panic!("fixture key is not an offload field: {key}"),
    }
}

#[test]
fn stored_values_coerce_as_python_lax_validation_does() {
    let fixture: Value = serde_json::from_str(COERCION_FIXTURE).expect("fixture parses");
    let cases = fixture["cases"]
        .as_array()
        .expect("fixture has a cases list");
    let accepted = cases.iter().filter(|case| case["accepted"] == true).count();
    assert!(
        accepted > 0 && accepted < cases.len(),
        "the fixture must hold accepted and refused rows"
    );
    let mismatches: Vec<String> = cases
        .iter()
        .filter_map(|case| {
            let key = case["key"].as_str().expect("key is a string");
            let stored = case["stored"].as_str().expect("stored is a string");
            let expected = (case["accepted"] == true, case["value"].clone());
            let mut source =
                MapConfigSource::new(BTreeMap::from([(key.to_string(), stored.to_string())]));
            let actual = match resolve(&mut source) {
                Ok(config) => (true, resolved_field(&config, key)),
                Err(_) => (false, Value::Null),
            };
            (actual != expected).then(|| {
                let shown: String = stored.chars().take(60).collect();
                format!("{key}={shown}: expected {expected:?}, resolved {actual:?}")
            })
        })
        .collect();
    assert_eq!(mismatches, Vec::<String>::new());
}

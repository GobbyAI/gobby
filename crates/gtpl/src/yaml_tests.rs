//! Reader rows recorded from Python's `load_strict_yaml`
//! (`tests/fixtures/yaml_reader_oracle.json`).

use serde_json::{Map, Value, json};

use super::decode;

const ORACLE: &str = include_str!("../tests/fixtures/yaml_reader_oracle.json");

fn rows() -> Vec<Value> {
    let oracle: Value = serde_json::from_str(ORACLE).expect("parse recorded oracle");
    oracle["rows"].as_array().expect("recorded rows").clone()
}

fn row(label: &str) -> Value {
    rows()
        .into_iter()
        .find(|row| row["label"] == label)
        .unwrap_or_else(|| panic!("recorded row {label}"))
}

/// Native's reading of the row's text: the JSON body, or `None` when the reader refuses it.
fn native(row: &Value) -> Option<Value> {
    decode(row["text"].as_str().expect("row text")).ok()
}

/// The oracle's description of a Python value, as the JSON a stored body holds.
fn expected(described: &Value) -> Value {
    match described {
        Value::Array(items) => Value::Array(items.iter().map(expected).collect()),
        Value::Object(fields) if fields.contains_key("int") => {
            serde_json::from_str(fields["int"].as_str().expect("int digits")).expect("int")
        }
        Value::Object(fields) if fields.contains_key("float") => {
            let text = fields["float"].as_str().expect("float repr");
            json!(text.parse::<f64>().expect("float"))
        }
        Value::Object(fields) if fields.contains_key("dict") => {
            let mut out = Map::new();
            for pair in fields["dict"].as_array().expect("dict pairs") {
                let key = pair[0].as_str().expect("string key").to_owned();
                out.insert(key, expected(&pair[1]));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

/// Pins the reader's tags as they are (Josh's ruling: no new parser dependency; the
/// divergence is a `debt:TPL` line in `docs/port/record.md`). A local `!` tag refuses the
/// file. The recorded unsupported non-local tags are dropped and their underlying values
/// read. That includes tags Python refuses with `ConstructorError` and tags whose Python
/// value (bytes, date, set, tuple) lies outside the JSON body model.
#[test]
fn yaml_reader_drops_non_local_tags_and_refuses_local_tags() {
    for (label, native_body) in [
        ("secondary_unknown_scalar", Some(json!({"value": "1"}))),
        ("secondary_unknown_sequence", Some(json!({"value": [1, 2]}))),
        (
            "secondary_unknown_mapping",
            Some(json!({"value": {"a": 1}})),
        ),
        ("secondary_python_tuple", Some(json!({"value": [1, 2]}))),
        ("verbatim_unknown_scalar", Some(json!({"value": "1"}))),
        ("verbatim_unknown_mapping", Some(json!({"value": {"a": 1}}))),
        ("local_scalar", None),
        ("tag_directive_unknown", Some(json!({"value": "1"}))),
    ] {
        let row = row(label);
        assert_eq!(row["error"], "ConstructorError", "{label}");
        assert_eq!(native(&row), native_body, "{label}");
    }
    for (label, native_body) in [
        ("secondary_binary", json!({"value": "aGk="})),
        ("secondary_timestamp", json!({"value": "2001-12-14"})),
        ("secondary_set", json!({"value": {"a": null}})),
        ("secondary_omap", json!({"value": [{"a": 1}]})),
        ("secondary_pairs", json!({"value": [{"a": 1}]})),
    ] {
        let row = row(label);
        let python = &row["ok"]["dict"][0][1];
        let python = python.get("python").or_else(|| python[0].get("python"));
        assert!(python.is_some(), "{label}: python accepts a non-JSON value");
        assert_eq!(native(&row), Some(native_body), "{label}");
    }
}

/// Fail-closed pins where Python returns a JSON value: an explicit null tag on an empty
/// scalar, and the non-specific `!` tag.
#[test]
fn yaml_reader_refuses_empty_null_tag_and_non_specific_tag() {
    for label in ["secondary_null", "non_specific_tag"] {
        let row = row(label);
        assert!(row.get("ok").is_some(), "{label}: python accepts it");
        assert_eq!(native(&row), None, "{label}");
    }
}

/// Pins the integer boundary (Josh's ruling; `debt:TPL`). Python keeps every integer exact.
/// Native reads `i64::MIN..=u64::MAX` exactly, refuses the rest of the 128-bit range, and
/// reads an integer beyond 128 bits as the nearest `f64`.
#[test]
fn yaml_reader_integer_boundary() {
    for label in ["two_to_64", "u128_max", "i64_min_minus_one"] {
        let row = row(label);
        assert!(row.get("ok").is_some(), "{label}: python accepts it");
        assert_eq!(native(&row), None, "{label}");
    }
    for (label, nearest) in [
        ("two_to_128", 3.402_823_669_209_385e38),
        ("i128_min_minus_one", -1.701_411_834_604_692_3e38),
    ] {
        let row = row(label);
        let native_body = native(&row).unwrap_or_else(|| panic!("{label}: native refuses"));
        assert_eq!(native_body, json!({"value": nearest}), "{label}");
        let python_digits = row["ok"]["dict"][0][1]["int"].as_str().expect("int digits");
        assert_ne!(
            native_body["value"].to_string(),
            python_digits,
            "{label}: python is exact"
        );
    }
}

/// Pins: the JSON core tags, the integer bounds and floats of the same size read as Python
/// reads them.
#[test]
fn yaml_reader_keeps_core_tags_boundary_integers_and_wide_floats() {
    for label in [
        "secondary_str",
        "secondary_int",
        "secondary_float",
        "secondary_bool",
        "secondary_seq",
        "secondary_map",
        "verbatim_str",
        "u64_max",
        "i64_min",
        "float_two_to_64_dotted",
        "float_two_to_64_exponent",
        "float_two_to_128_dotted",
    ] {
        let row = row(label);
        let text = row["text"].as_str().expect("row text");
        let native = decode(text).unwrap_or_else(|error| panic!("{label}: {error}"));
        assert_eq!(native, expected(&row["ok"]), "{label}");
    }
}

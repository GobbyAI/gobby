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

/// Returns the row's label when native accepts its text.
fn accepted(label: &str) -> Option<String> {
    let row = row(label);
    let text = row["text"].as_str().expect("row text");
    decode(text).is_ok().then(|| label.to_owned())
}

/// Python refuses every tag SafeLoader has no constructor for. Native refuses them too, and
/// also refuses SafeLoader's binary, timestamp, set, omap and pairs, whose values a JSON body
/// cannot hold.
#[test]
fn yaml_reader_refuses_tags_python_refuses_or_json_cannot_hold() {
    let mut accepted_rows = Vec::new();
    for label in [
        "secondary_unknown_scalar",
        "secondary_unknown_sequence",
        "secondary_unknown_mapping",
        "secondary_python_tuple",
        "verbatim_unknown_scalar",
        "verbatim_unknown_mapping",
        "local_scalar",
        "tag_directive_unknown",
    ] {
        assert_eq!(row(label)["error"], "ConstructorError", "{label}");
        accepted_rows.extend(accepted(label));
    }
    for label in [
        "secondary_binary",
        "secondary_timestamp",
        "secondary_set",
        "secondary_omap",
        "secondary_pairs",
    ] {
        assert!(row(label).get("ok").is_some(), "{label}: python accepts it");
        accepted_rows.extend(accepted(label));
    }
    assert!(
        accepted_rows.is_empty(),
        "native accepted {accepted_rows:?}"
    );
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

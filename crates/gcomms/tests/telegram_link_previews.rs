//! Link preview vectors. `fixtures/telegram_link_previews.json` holds settings with what
//! Python's `normalize_link_preview_options` and `resolve_link_preview_options` returned
//! or the `ValueError` each raised.

use gobby_comms::telegram_link_previews::{
    LinkPreviewError, normalize_link_preview_options, resolve_link_preview_options,
};
use serde_json::{Map, Value, json};

fn fixture() -> Value {
    serde_json::from_str(include_str!("fixtures/telegram_link_previews.json")).expect("fixture")
}

fn outcome(got: Result<Option<Map<String, Value>>, LinkPreviewError>) -> Value {
    match got {
        Ok(options) => json!({"ok": options}),
        Err(error) => json!({"error": error.to_string()}),
    }
}

#[test]
fn a_setting_is_checked_as_python_checks_it() {
    let fixture = fixture();
    let cases = fixture["normalize"].as_array().expect("normalize cases");
    assert_eq!(cases.len(), 9);
    for case in cases {
        let got = outcome(normalize_link_preview_options(&case["value"], "f"));
        assert_eq!(got, case["expected"], "value {}", case["value"]);
    }
}

/// An unsupported field's name is repeated only when it is a short plain identifier, and
/// at most eight are listed, so a hostile key cannot carry text or control characters out.
/// A Rust difference: Python lists every key as given.
#[test]
fn hostile_field_names_are_not_repeated() {
    let mut value = Map::new();
    value.insert("secret\u{1b}[2J\nline".to_owned(), json!(1));
    value.insert("x".repeat(65), json!(1));
    for index in 0..9 {
        value.insert(format!("k{index}"), json!(1));
    }
    let got = outcome(normalize_link_preview_options(&Value::Object(value), "f"));
    assert_eq!(
        got,
        json!({"error": "f contains unsupported fields: k0, k1, k2, k3, k4, k5, k6, k7, \
                         and 3 more"})
    );

    let mut value = Map::new();
    value.insert("secret\u{1b}[2J\nline".to_owned(), json!(1));
    value.insert("x".repeat(65), json!(1));
    value.insert("plain_key".to_owned(), json!(1));
    let got = outcome(normalize_link_preview_options(&Value::Object(value), "f"));
    assert_eq!(
        got,
        json!({"error": "f contains unsupported fields: plain_key, <unprintable field>, \
                         <unprintable field>"})
    );
}

#[test]
fn a_message_setting_overrides_the_channel_default() {
    let fixture = fixture();
    let cases = fixture["resolve"].as_array().expect("resolve cases");
    assert_eq!(cases.len(), 8);
    for case in cases {
        let default = case["default"].as_object();
        let metadata = case["metadata"].as_object().expect("metadata");
        let got = outcome(resolve_link_preview_options(default, metadata));
        assert_eq!(
            got,
            case["expected"],
            "default {} with {}",
            case["default"],
            metadata.len()
        );
    }
}

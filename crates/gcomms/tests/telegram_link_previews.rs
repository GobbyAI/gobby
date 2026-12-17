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

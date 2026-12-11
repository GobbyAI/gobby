use std::ffi::OsStr;

use super::droid_auth_hint;

/// Python `_DROID_AUTH_ERROR_HINT` (_text_generation_adapters.py:71-74).
const HINT: &str = "Droid ran in an isolated temporary home; set FACTORY_API_KEY for headless auth \
                    without reusing your real Droid session state.";

#[test]
fn unauthorized_message_without_factory_key_gains_hint() {
    assert_eq!(
        droid_auth_hint("Error: 401 Unauthorized".into(), None),
        format!("Error: 401 Unauthorized {HINT}")
    );
}

#[test]
fn hyphenated_log_in_message_gains_hint() {
    assert_eq!(
        droid_auth_hint("Please log-in again".into(), None),
        format!("Please log-in again {HINT}")
    );
}

#[test]
fn empty_factory_key_counts_as_absent() {
    assert_eq!(
        droid_auth_hint("Error: 401 Unauthorized".into(), Some(OsStr::new(""))),
        format!("Error: 401 Unauthorized {HINT}")
    );
}

#[test]
fn present_factory_key_suppresses_hint_born_passing() {
    assert_eq!(
        droid_auth_hint(
            "Error: 401 Unauthorized".into(),
            Some(OsStr::new("synthetic-factory-key"))
        ),
        "Error: 401 Unauthorized"
    );
}

#[test]
fn message_without_auth_marker_is_unchanged_born_passing() {
    assert_eq!(
        droid_auth_hint("Synthetic droid refusal.".into(), None),
        "Synthetic droid refusal."
    );
}

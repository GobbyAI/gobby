use gobby_runtime::config::StateDocument;

use super::{ConfigError, StateReadError, state_read_error};

const SENTINEL: &str = "fixture-leaked-plaintext";

/// A stored binding that is a string where `SealedBinding` belongs: serde's message quotes
/// the string.
#[test]
fn malformed_state_never_reaches_the_error() {
    let stored = format!(
        r#"{{"desired_values": {{}}, "active_values": {{}}, "desired_overrides": {{}},
"pending_restart_keys": [], "failed_live_keys": {{}}, "desired_bindings": {{}},
"active_bindings": {{"ai.embeddings.api_key": "{SENTINEL}"}}}}"#
    );
    let Err(parse) = serde_json::from_str::<StateDocument>(&stored) else {
        panic!("a string is not a sealed binding");
    };
    assert!(
        parse.to_string().contains(SENTINEL),
        "the fixture reaches serde's quoting"
    );
    let (line, column) = (parse.line(), parse.column());
    let error: Box<dyn std::error::Error + Send + Sync> = Box::new(parse);

    let refused = state_read_error(&*error);
    assert!(!format!("{refused:?}").contains(SENTINEL));
    let ConfigError::Database(cause) = refused else {
        panic!("a state read failure is a database error: {refused:?}");
    };
    assert!(!cause.to_string().contains(SENTINEL));
    assert_eq!(
        cause.downcast_ref::<StateReadError>(),
        Some(&StateReadError::Malformed { line, column })
    );
}

#[test]
fn other_read_failures_keep_only_their_category() {
    let error: Box<dyn std::error::Error + Send + Sync> = SENTINEL.into();
    let refused = state_read_error(&*error);
    assert!(!format!("{refused:?}").contains(SENTINEL));
    let ConfigError::Database(cause) = refused else {
        panic!("a state read failure is a database error: {refused:?}");
    };
    assert_eq!(
        cause.downcast_ref::<StateReadError>(),
        Some(&StateReadError::Unreadable)
    );
}
